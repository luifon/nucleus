//! SQLite store for reminders (ADR-006).
//!
//! Three tables share `memory/reminders.db`:
//!
//! - `reminders` — the canonical record: body, cron expression, lifecycle
//!   status, denormalized `next_fire_at`. One row per scheduled thing.
//! - `reminder_channels` — per-fire delivery state. A reminder fans out
//!   into N channels; each row tracks retries independently. Reset to
//!   `pending` after every successful fire.
//! - `reminder_fires` — append-only audit log. One row per (fire,
//!   channel) attempt, success or failure.
//!
//! Cron expressions are 5-field standard cron, evaluated in `NUCLEUS_TZ`
//! (default `America/Sao_Paulo`). `next_fire_at` and `last_fired_at` are
//! stored as UTC RFC3339.
//!
//! Channel codes (used in `reminder_channels.channel`):
//!   - "discord-home"  → DISCORD_HOME_CHANNEL_ID
//!   - "whatsapp-dm"   → WhatsApp DM to the operator (per
//!                       WHATSAPP_ALLOWED_DM_JIDS; via outbound_queue
//!                       in memory/whatsapp.db)
//!   - "calendar"      → Google Calendar event via JARVIS + Claude.ai
//!                       Calendar MCP (ADR-007)
//!   - "ntfy"          → push notification to the operator's phone through
//!                       the ntfy server in NUCLEUS_NTFY_URL (ADR-037)
//!   - "model-recommendation" → the reply of the monthly model comparison
//!                       (ADR-049 C6) is filed as the one open
//!                       recommendation in memory/models.db: a needs-you
//!                       item whose text the dashboard shows; nothing is
//!                       sent anywhere
//!
//! Brain-dump group routing is NOT exposed as a reminder channel: the
//! brain-dump pipeline owns that surface (capture-only). Reminders go
//! to the operator's DM.

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, TimeZone, Utc};
use chrono_tz::Tz;
use croner::Cron;
use sqlx::{Row, SqlitePool};
use std::path::Path;
use std::str::FromStr;

pub const CHANNEL_DISCORD_HOME: &str = "discord-home";
/// WhatsApp DM to the operator's JID (ADR-005b). Posts to the first
/// entry of WHATSAPP_ALLOWED_DM_JIDS; the channel is unavailable if
/// that list is empty.
pub const CHANNEL_WHATSAPP_DM: &str = "whatsapp-dm";
/// Calendar event delivery via JARVIS + Claude.ai Calendar MCP (ADR-007).
pub const CHANNEL_CALENDAR: &str = "calendar";
/// Push notification through ntfy (ADR-037). Unavailable unless the three
/// NUCLEUS_NTFY_* variables are set.
pub const CHANNEL_NTFY: &str = "ntfy";
/// ADR-049 C6: file the skill-fire's reply as the model comparison's
/// recommendation (`nucleus_core::models::check::file_recommendation`).
pub const CHANNEL_MODEL_RECOMMENDATION: &str = "model-recommendation";

pub const KNOWN_CHANNELS: &[&str] = &[
    CHANNEL_DISCORD_HOME,
    CHANNEL_WHATSAPP_DM,
    CHANNEL_CALENDAR,
    CHANNEL_NTFY,
    CHANNEL_MODEL_RECOMMENDATION,
];

/// Per-channel retry budget before marking the channel `failed` for this fire.
pub const MAX_ATTEMPTS: i64 = 3;

pub fn is_known_channel(c: &str) -> bool {
    KNOWN_CHANNELS.contains(&c)
}

/// Resolve the operator's timezone for cron evaluation. Prefers
/// `NUCLEUS_TZ`, falls back to POSIX `TZ`, then to `America/Sao_Paulo`
/// per ADR-006.
pub fn nucleus_tz() -> Tz {
    tz_from(std::env::var("NUCLEUS_TZ").ok().as_deref(), std::env::var("TZ").ok().as_deref())
}

/// [`nucleus_tz`] from the values of `NUCLEUS_TZ` and `TZ`.
pub fn tz_from(nucleus_tz: Option<&str>, tz: Option<&str>) -> Tz {
    for c in [nucleus_tz, tz].into_iter().flatten() {
        if c.is_empty() {
            continue;
        }
        if let Ok(tz) = c.parse::<Tz>() {
            return tz;
        }
    }
    chrono_tz::America::Sao_Paulo
}

pub async fn open(path: &Path) -> Result<SqlitePool> {
    let pool = nucleus_core::db::open(path).await?;
    nucleus_core::migrate::migrate(&pool, &SCHEMA).await?;
    Ok(pool)
}

/// Versioned migrations (ADR-020). v1 is this DB's historical
/// `ensure_schema` body, which heals a pre-ADR-006 DB.
pub const MIGRATIONS: &[nucleus_core::migrate::Migration] = &[
    nucleus_core::migrate::Migration {
        version: 1,
        name: "baseline-adr006-008-015",
        step: nucleus_core::migrate::Step::Rust(baseline_v1),
    },
    // ADR-024: condition watcher. When condition_cmd is set, a due tick
    // runs it (sh -c, 15s timeout) and only exit 0 lets the reminder
    // fire; a gated tick advances the schedule silently. condition_mode:
    // 'while-true' (default) fires on every truthy evaluation, 'change'
    // only on a false→true transition. condition_state /
    // condition_checked_at record the last evaluation in place —
    // deliberately NOT one audit row per gated tick (a */5 watcher
    // would write 288 rows/day of noise).
    nucleus_core::migrate::Migration {
        version: 2,
        name: "adr024-condition-watchers",
        step: nucleus_core::migrate::Step::Sql(
            "ALTER TABLE reminders ADD COLUMN condition_cmd TEXT;
             ALTER TABLE reminders ADD COLUMN condition_mode TEXT;
             ALTER TABLE reminders ADD COLUMN condition_state INTEGER;
             ALTER TABLE reminders ADD COLUMN condition_checked_at TEXT",
        ),
    },
    // Per-reminder ⚠-alert cooldown: three identical alerts in 90 minutes
    // for one wedged heartbeat window (2026-07-19) showed that exhausted
    // occurrences of the SAME reminder need dedup, not just retry-aware
    // gating within one occurrence.
    nucleus_core::migrate::Migration {
        version: 3,
        name: "alert-cooldown",
        step: nucleus_core::migrate::Step::Sql(
            "ALTER TABLE reminders ADD COLUMN last_alerted_at TEXT",
        ),
    },
    // Per-reminder watcher timeout. The original hard 5s killed a watcher
    // that reads the vault: on 2026-08-24 one such watcher (~3.3s warm)
    // blew past it on one tick and that day's fire was lost, because a
    // broken watcher advances the cron. NULL = the DEFAULT_CONDITION_TIMEOUT
    // in main.rs, which is generous enough for a watcher that only shells
    // out; a watcher that reads files sets its own.
    nucleus_core::migrate::Migration {
        version: 4,
        name: "condition-timeout",
        step: nucleus_core::migrate::Step::Sql(
            "ALTER TABLE reminders ADD COLUMN condition_timeout_secs INTEGER",
        ),
    },
    // Failure-streak counter behind the escalating alert gate. The v3
    // cooldown dedups by TIME alone, so a reminder that keeps failing goes
    // quiet after its first ⚠: on 2026-08-24 twelve consecutive heartbeat
    // failures produced one message and then 85 minutes of silence, while
    // the reminder whose job is to report trouble was the broken one.
    // Counts consecutive failed occurrences; reset to 0 on any success.
    nucleus_core::migrate::Migration {
        version: 5,
        name: "failure-streak",
        step: nucleus_core::migrate::Step::Sql(
            "ALTER TABLE reminders ADD COLUMN consecutive_failures INTEGER NOT NULL DEFAULT 0",
        ),
    },
    // Deterministic fallback content. A skill-fire that cannot spawn its
    // session produces nothing at all, so on 2026-08-28 a day of daily-report preps
    // was simply lost while the underlying data script kept working fine.
    // When the fire gives up, this command runs and its stdout is delivered
    // in place of a bare failure alert: degraded content beats silence.
    nucleus_core::migrate::Migration {
        version: 6,
        name: "fallback-cmd",
        step: nucleus_core::migrate::Step::Sql(
            "ALTER TABLE reminders ADD COLUMN fallback_cmd TEXT",
        ),
    },
    // Per-reminder daily-session continuity. A high-frequency skill-fire
    // (the ADR-026 heartbeat, */30) spawned a fresh claude session every
    // tick — ~29 transcripts/day cluttering `claude --resume`. With
    // daily_session set, the worker resumes one session per local day
    // (tracked in reminder_daily_session). Flip the existing heartbeat row;
    // fresh installs get the flag from the seed.
    nucleus_core::migrate::Migration {
        version: 7,
        name: "daily-session",
        step: nucleus_core::migrate::Step::Sql(
            "ALTER TABLE reminders ADD COLUMN daily_session INTEGER NOT NULL DEFAULT 0;
             UPDATE reminders SET daily_session = 1
               WHERE created_by = 'system' AND title = 'heartbeat';
             CREATE TABLE IF NOT EXISTS reminder_daily_session (
                 reminder_id  INTEGER PRIMARY KEY,
                 session_date TEXT NOT NULL,
                 session_id   TEXT NOT NULL
             )",
        ),
    },
    // Daily-session continuity moved to core's chore state (ADR-029,
    // `memory/chore_state.db`, keyed `reminder-<id>`) so the distiller and
    // the skill-gap-learner share the mechanism instead of each growing a
    // table. The per-reminder opt-in column stays; only the bookkeeping
    // table goes. Cost of the move: the day it lands, one extra transcript
    // for each daily-session reminder.
    nucleus_core::migrate::Migration {
        version: 8,
        name: "daily-session-to-core",
        step: nucleus_core::migrate::Step::Sql("DROP TABLE IF EXISTS reminder_daily_session"),
    },
    // ADR-051 reminder series: a fire that reached the operator records its
    // slot here first; the tick files the linked series in the ledger and
    // retries until that write succeeds.
    nucleus_core::migrate::Migration {
        version: 9,
        name: "series-filings",
        step: nucleus_core::migrate::Step::Sql(SERIES_FILINGS_SCHEMA),
    },
    // ADR-043 review H6: the start of a channel attempt is committed before
    // the external action (a message, an invite, a session), and the
    // outcome clears it. A row that still has it when the next tick reads
    // it belongs to an attempt interrupted between the action and its
    // receipt (a crash, a job stopped for a restore): the outcome is
    // unknown, so the channel is held for the operator and never run again
    // automatically. A rollback's reconciliation reads the same column.
    nucleus_core::migrate::Migration {
        version: 10,
        name: "channel-attempt-started",
        step: nucleus_core::migrate::Step::Sql("ALTER TABLE reminder_channels ADD COLUMN attempt_started_at TEXT"),
    },
    nucleus_core::migrate::Migration {
        version: 11,
        name: "agent-fires",
        // ADR-049 C12 (D12.3): a skill-fire may name an agent; its fire
        // becomes that agent's task through intake. `text_by`: who wrote
        // the text (`operator` at his terminal, `session` otherwise).
        step: nucleus_core::migrate::Step::Sql("ALTER TABLE reminders ADD COLUMN agent TEXT; ALTER TABLE reminders ADD COLUMN text_by TEXT"),
    },
    nucleus_core::migrate::Migration {
        version: 12,
        name: "cancel-time",
        step: nucleus_core::migrate::Step::Rust(reconcile_cancel_time),
    },
];

/// The text a held channel carries in `last_error` (code-owned English).
pub const INTERRUPTED_ATTEMPT: &str = "held: an earlier attempt was interrupted before its outcome was recorded; the action may have happened. Check it and fire the reminder again by hand if needed";

/// This database and its migrations (ADR-043).
pub const SCHEMA: nucleus_core::migrate::Schema = nucleus_core::migrate::Schema { db: crate::DB_PATH, migrations: MIGRATIONS };

const SERIES_FILINGS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS series_filings (
                 reminder_id  INTEGER NOT NULL,
                 slot         TEXT    NOT NULL,
                 recorded_at  TEXT    NOT NULL,
                 filed_at     TEXT,
                 attempts     INTEGER NOT NULL DEFAULT 0,
                 last_error   TEXT,
                 PRIMARY KEY (reminder_id, slot)
             )";

fn reconcile_cancel_time(pool: &SqlitePool) -> futures::future::BoxFuture<'_, Result<()>> {
    Box::pin(async move {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        // The old branch's v9 recorded cancel-time instead of series-filings.
        sqlx::query(SERIES_FILINGS_SCHEMA).execute(&mut *tx).await?;
        nucleus_core::migrate::require_table_definition(&mut tx, "series_filings", SERIES_FILINGS_SCHEMA).await?;
        sqlx::query("UPDATE schema_migrations SET name = 'series-filings' WHERE version = 9 AND name = 'cancel-time'")
            .execute(&mut *tx).await?;
        let shape: Option<(String, i64, Option<String>, i64, i64)> = sqlx::query_as(
            r#"SELECT type, "notnull", dflt_value, pk, hidden
                 FROM pragma_table_xinfo('reminders') WHERE name = 'cancel_recorded_at'"#,
        ).fetch_optional(&mut *tx).await?;
        match shape {
            None => {
                sqlx::query("ALTER TABLE reminders ADD COLUMN cancel_recorded_at TEXT")
                    .execute(&mut *tx).await?;
            }
            Some((ty, 0, None, 0, 0)) if ty == "TEXT" => {}
            Some(_) => anyhow::bail!("unexpected schema for reminders.cancel_recorded_at: expected nullable TEXT"),
        }
        tx.commit().await?;
        Ok(())
    })
}

fn baseline_v1(pool: &SqlitePool) -> futures::future::BoxFuture<'_, Result<()>> {
    Box::pin(ensure_schema(pool))
}

/// Add ADR-006 columns + tables idempotently. Pre-ADR-006 columns
/// (`due_at`, `fired_at`, `fired_msg_id`, `cancelled_at`) are left in
/// place but no longer written by the new code path; they survive as
/// dead columns so the migration can replay safely on any historical
/// snapshot.
///
/// Since ADR-020 this is migration v1 (run-once, recorded in
/// `schema_migrations`) rather than an every-boot pass. Notably the
/// channel-rename sweep at the bottom now runs once — correct going
/// forward, since the legacy channel names can no longer be written.
async fn ensure_schema(pool: &SqlitePool) -> Result<()> {
    // Base shape for fresh installs. On DBs that pre-date ADR-006,
    // this is a no-op (the table already exists with the legacy
    // shape, including the NOT NULL `due_at` column); the ALTERs +
    // backfill + DROP COLUMN sweep below brings them to parity.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS reminders (
            id              INTEGER PRIMARY KEY AUTOINCREMENT,
            body            TEXT    NOT NULL,
            cron            TEXT,
            one_shot        INTEGER NOT NULL DEFAULT 0,
            status          TEXT    NOT NULL DEFAULT 'active',
            next_fire_at    TEXT,
            last_fired_at   TEXT,
            paused_until    TEXT,
            created_at      TEXT    NOT NULL,
            created_by      TEXT    NOT NULL DEFAULT 'user',
            system_prompt   TEXT
        );
        "#,
    )
    .execute(pool)
    .await?;

    // Additive ALTERs for DBs that pre-date ADR-006/008. SQLite has no
    // `ADD COLUMN IF NOT EXISTS`, so we tolerate "duplicate column"
    // errors explicitly.
    let alters = [
        "ALTER TABLE reminders ADD COLUMN cron TEXT",
        "ALTER TABLE reminders ADD COLUMN one_shot INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE reminders ADD COLUMN next_fire_at TEXT",
        "ALTER TABLE reminders ADD COLUMN last_fired_at TEXT",
        "ALTER TABLE reminders ADD COLUMN paused_until TEXT",
        "ALTER TABLE reminders ADD COLUMN created_by TEXT NOT NULL DEFAULT 'user'",
        // ADR-008: when set, the reminder spawns a one-shot Claude
        // session at fire time and uses this string as the ask()
        // payload (NOT as a literal --append-system-prompt — the
        // firing path adds a generic reminders persona for that).
        // body XOR system_prompt is enforced in code, not SQL.
        "ALTER TABLE reminders ADD COLUMN system_prompt TEXT",
        // ADR-015: short human-friendly name shown in nucleus-dashboard
        // /cron + /reminders. For --body reminders the body is usually
        // descriptive enough on its own (default = NULL); for
        // --system-prompt reminders the prompt reads as instructions,
        // not as a name, so a title is strongly recommended.
        "ALTER TABLE reminders ADD COLUMN title TEXT",
    ];
    for stmt in alters {
        if let Err(e) = sqlx::query(stmt).execute(pool).await {
            let msg = e.to_string();
            // sqlx wraps the SQLite error; both "duplicate column" and
            // "already exists" surface in different sqlite versions.
            if !msg.contains("duplicate column") && !msg.contains("already exists") {
                return Err(anyhow!("schema migration failed on `{stmt}`: {e}"));
            }
        }
    }

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_reminders_next_fire
              ON reminders(next_fire_at)
              WHERE next_fire_at IS NOT NULL",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS reminder_channels (
            reminder_id     INTEGER NOT NULL REFERENCES reminders(id) ON DELETE CASCADE,
            channel         TEXT    NOT NULL,
            status          TEXT    NOT NULL DEFAULT 'pending',
            attempts        INTEGER NOT NULL DEFAULT 0,
            last_error      TEXT,
            last_attempt_at TEXT,
            PRIMARY KEY (reminder_id, channel)
        );
        "#,
    )
    .execute(pool)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS reminder_fires (
            id              INTEGER PRIMARY KEY AUTOINCREMENT,
            reminder_id     INTEGER NOT NULL REFERENCES reminders(id) ON DELETE CASCADE,
            fired_at        TEXT    NOT NULL,
            channel         TEXT    NOT NULL,
            success         INTEGER NOT NULL,
            msg_id          TEXT,
            error           TEXT
        );
        "#,
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_reminder_fires_at ON reminder_fires(fired_at DESC)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_reminder_fires_reminder
              ON reminder_fires(reminder_id, fired_at DESC)",
    )
    .execute(pool)
    .await?;

    backfill_pre_adr6(pool).await?;

    // Drop the legacy index that pins `due_at` — without this, the
    // subsequent DROP COLUMN due_at fails (SQLite forbids dropping
    // indexed columns).
    let _ = sqlx::query("DROP INDEX IF EXISTS idx_reminders_due_status")
        .execute(pool)
        .await;

    // Now that any legacy rows have been converted, drop the dead
    // columns. SQLite 3.35+ (macOS Sequoia, all supported hosts)
    // supports DROP COLUMN; ignore "no such column" errors for
    // fresh installs where they were never created.
    let drops = [
        "ALTER TABLE reminders DROP COLUMN due_at",
        "ALTER TABLE reminders DROP COLUMN channel",
        "ALTER TABLE reminders DROP COLUMN fired_at",
        "ALTER TABLE reminders DROP COLUMN fired_msg_id",
        "ALTER TABLE reminders DROP COLUMN cancelled_at",
    ];
    for stmt in drops {
        if let Err(e) = sqlx::query(stmt).execute(pool).await {
            let msg = e.to_string();
            if !msg.contains("no such column") {
                return Err(anyhow!("dropping legacy column failed on `{stmt}`: {e}"));
            }
        }
    }

    // WhatsApp reminders go to DM only. The historical "alfred" (persona
    // name) and "whatsapp-group" (venue rename of alfred) and "braindump"
    // (capture surface mis-used as a reminder channel) all route reminder
    // delivery to a group — the wrong default for personal reminders.
    // Sweep them all to "whatsapp-dm" idempotently, once (migration v1).
    sqlx::query(
        "UPDATE reminder_channels SET channel = 'whatsapp-dm'
         WHERE channel IN ('alfred', 'whatsapp-group', 'braindump')",
    )
    .execute(pool)
    .await?;

    Ok(())
}

/// Convert pre-ADR-006 rows (those with `due_at` set but `cron` NULL)
/// into the new shape: synthesize a one-shot cron from `due_at`, copy
/// `due_at` → `next_fire_at`, map the old status, and seed a
/// `reminder_channels` row from the legacy `channel` column.
///
/// Idempotent: only touches rows where `cron IS NULL`.
async fn backfill_pre_adr6(pool: &SqlitePool) -> Result<()> {
    // Backfill only runs when the legacy `due_at` column is still
    // present (pre-ADR-006 DBs). On fresh installs and on DBs already
    // migrated, this is a no-op — preventing the "no such column"
    // failure mode when the second leg of the migration (DROP COLUMN
    // sweep) ran successfully on a previous boot.
    let cols: Vec<String> = sqlx::query("PRAGMA table_info(reminders)")
        .fetch_all(pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| r.get::<String, _>("name"))
        .collect();
    if !cols.iter().any(|n| n == "due_at") {
        return Ok(());
    }

    let rows = sqlx::query(
        "SELECT id, due_at, channel, status, fired_at, cancelled_at
           FROM reminders
          WHERE cron IS NULL",
    )
    .fetch_all(pool)
    .await?;

    if rows.is_empty() {
        return Ok(());
    }

    let tz = nucleus_tz();
    for r in rows {
        let id: i64 = r.get("id");
        let due_at: Option<String> = r.try_get("due_at").ok();
        let channel: Option<String> = r.try_get("channel").ok();
        let old_status: String = r.get("status");
        let fired_at: Option<String> = r.try_get("fired_at").ok();
        let cancelled_at: Option<String> = r.try_get("cancelled_at").ok();

        let Some(due_at) = due_at else {
            // No legacy timestamp to convert; mark cancelled so the
            // ticker ignores it. This shouldn't happen in real data.
            sqlx::query("UPDATE reminders SET cron = '0 0 1 1 *', one_shot = 1, status = 'cancelled' WHERE id = ?1")
                .bind(id).execute(pool).await?;
            continue;
        };

        let due_utc = DateTime::parse_from_rfc3339(&due_at)
            .map(|d| d.with_timezone(&Utc))
            .context("legacy due_at parse")?;
        let local = due_utc.with_timezone(&tz);
        // Cron: minute hour day month *  — every year on this date, but
        // the one_shot flag prevents repeat firing.
        let cron = format!(
            "{} {} {} {} *",
            local.format("%M"),
            local.format("%-H"),
            local.format("%-d"),
            local.format("%-m"),
        );

        let (new_status, next_fire_at): (&str, Option<String>) = match old_status.as_str() {
            "pending" => ("pending", Some(due_utc.to_rfc3339())),
            "fired" => ("fired", None),
            "cancelled" => ("cancelled", None),
            _ => ("cancelled", None),
        };

        sqlx::query(
            "UPDATE reminders
                SET cron = ?1,
                    one_shot = 1,
                    status = ?2,
                    next_fire_at = ?3,
                    last_fired_at = COALESCE(?4, last_fired_at),
                    paused_until = COALESCE(paused_until, NULL),
                    created_by = COALESCE(NULLIF(created_by, ''), 'user')
              WHERE id = ?5",
        )
        .bind(&cron)
        .bind(new_status)
        .bind(&next_fire_at)
        .bind(&fired_at)
        .bind(id)
        .execute(pool)
        .await?;

        // Synthesize the channel row. If the row was already
        // `fired`/`cancelled`, mark the channel as `sent`/`failed`
        // accordingly so the next reset logic doesn't try to redeliver
        // ancient history.
        if let Some(ch) = channel {
            let ch_status = match new_status {
                "pending" => "pending",
                "fired" => "sent",
                _ => "failed",
            };
            sqlx::query(
                "INSERT OR IGNORE INTO reminder_channels
                    (reminder_id, channel, status, attempts, last_attempt_at)
                 VALUES (?1, ?2, ?3, 0, ?4)",
            )
            .bind(id)
            .bind(&ch)
            .bind(ch_status)
            .bind(fired_at.clone().or(cancelled_at.clone()))
            .execute(pool)
            .await?;
        }
    }

    tracing::info!("reminders: backfilled pre-ADR-006 rows");
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, ts_rs::TS)]
#[ts(export)]
pub struct Reminder {
    // JSON numbers, not bigint — values fit f64 (ADR-020 typegen)
    #[ts(type = "number")]
    pub id: i64,
    /// ADR-015: short human-friendly name. When None, display layers
    /// fall back to `body` (if non-empty) or a derived label from
    /// `system_prompt`. Skill-fire reminders should always set this.
    pub title: Option<String>,
    pub body: String,
    pub cron: String,
    pub one_shot: bool,
    pub status: String,
    pub next_fire_at: Option<String>,
    pub last_fired_at: Option<String>,
    pub paused_until: Option<String>,
    pub created_at: String,
    pub created_by: String,
    /// ADR-008: when Some, this reminder fires by spawning a one-shot
    /// Claude session and using the stored string as the first ask()
    /// payload (the firing path adds its own generic persona via
    /// --append-system-prompt). XOR with `body`: exactly one is
    /// non-empty, enforced at CLI insert time.
    pub system_prompt: Option<String>,
    /// ADR-049 C12 (D12.3): the agent whose task a fire becomes (through
    /// intake's rule for scheduled jobs); None = today's skill-fire path.
    pub agent: Option<String>,
    /// Who wrote `system_prompt` of an agent fire: `operator` (his
    /// terminal) or `session`.
    pub text_by: Option<String>,
    /// ADR-024: shell command gating fires (exit 0 = fire). None = ungated.
    pub condition_cmd: Option<String>,
    /// ADR-024: 'while-true' (default when None) or 'change'.
    pub condition_mode: Option<String>,
    /// ADR-024: last condition evaluation (true = fired-eligible), None =
    /// never evaluated.
    pub condition_state: Option<bool>,
    pub condition_checked_at: Option<String>,
    /// ADR-024: seconds this reminder's watcher may run before it counts as
    /// broken. None = the built-in default.
    #[ts(type = "number | null")]
    pub condition_timeout_secs: Option<i64>,
    /// Last time an outer-error ⚠ alert was delivered for this reminder
    /// (alert-cooldown dedup; not part of the fire audit trail).
    pub last_alerted_at: Option<String>,
    /// Consecutive failed occurrences, reset to 0 on any success. Drives
    /// the escalating alert gate so a long outage can't go quiet.
    #[ts(type = "number")]
    pub consecutive_failures: i64,
    /// Shell command whose stdout is delivered when a skill-fire gives up.
    /// None = no fallback; the operator gets the plain failure alert.
    pub fallback_cmd: Option<String>,
    /// Opt-in daily-session continuity (migration v7): the worker resumes
    /// one claude session per local day for this reminder instead of
    /// spawning fresh each fire. Set on the heartbeat. Worker-internal, not
    /// a dashboard field.
    #[ts(skip)]
    pub daily_session: bool,
}

#[derive(Debug, Clone, serde::Serialize, ts_rs::TS)]
#[ts(export)]
pub struct ChannelRow {
    #[ts(type = "number")]
    pub reminder_id: i64,
    pub channel: String,
    pub status: String,
    #[ts(type = "number")]
    pub attempts: i64,
    pub last_error: Option<String>,
    pub last_attempt_at: Option<String>,
}

async fn load_reminder(pool: &SqlitePool, id: i64) -> Result<Option<Reminder>> {
    let row = sqlx::query(
        "SELECT id, title, body, cron, one_shot, status, next_fire_at,
                last_fired_at, paused_until, created_at, created_by,
                system_prompt, condition_cmd, condition_mode,
                condition_state, condition_checked_at, condition_timeout_secs,
                last_alerted_at, consecutive_failures, fallback_cmd, daily_session
           FROM reminders WHERE id = ?1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(row_to_reminder))
}

fn row_to_reminder(r: sqlx::sqlite::SqliteRow) -> Reminder {
    Reminder {
        id: r.get("id"),
        title: r.try_get::<Option<String>, _>("title").ok().flatten(),
        body: r.get("body"),
        cron: r.try_get::<Option<String>, _>("cron").ok().flatten().unwrap_or_default(),
        one_shot: r.try_get::<i64, _>("one_shot").unwrap_or(0) != 0,
        status: r.get("status"),
        next_fire_at: r.try_get::<Option<String>, _>("next_fire_at").ok().flatten(),
        last_fired_at: r.try_get::<Option<String>, _>("last_fired_at").ok().flatten(),
        paused_until: r.try_get::<Option<String>, _>("paused_until").ok().flatten(),
        created_at: r.get("created_at"),
        created_by: r.try_get::<Option<String>, _>("created_by").ok().flatten().unwrap_or_else(|| "user".into()),
        system_prompt: r.try_get::<Option<String>, _>("system_prompt").ok().flatten(),
        agent: r.try_get::<Option<String>, _>("agent").ok().flatten(),
        text_by: r.try_get::<Option<String>, _>("text_by").ok().flatten(),
        condition_cmd: r.try_get::<Option<String>, _>("condition_cmd").ok().flatten(),
        condition_mode: r.try_get::<Option<String>, _>("condition_mode").ok().flatten(),
        condition_state: r
            .try_get::<Option<i64>, _>("condition_state")
            .ok()
            .flatten()
            .map(|v| v != 0),
        condition_checked_at: r.try_get::<Option<String>, _>("condition_checked_at").ok().flatten(),
        condition_timeout_secs: r.try_get::<Option<i64>, _>("condition_timeout_secs").ok().flatten(),
        last_alerted_at: r.try_get::<Option<String>, _>("last_alerted_at").ok().flatten(),
        consecutive_failures: r.try_get::<i64, _>("consecutive_failures").unwrap_or(0),
        fallback_cmd: r.try_get::<Option<String>, _>("fallback_cmd").ok().flatten(),
        daily_session: r.try_get::<i64, _>("daily_session").unwrap_or(0) != 0,
    }
}

/// The claude session id this reminder used on `date` (local `YYYY-MM-DD`),
/// if one was recorded. Drives daily-session continuity: a match means the
/// fire resumes that session instead of spawning fresh.
/// Parse a cron expression and compute the next match strictly after
/// `from`, interpreted in `tz`, returned as UTC.
pub fn next_match_utc(cron: &str, from: DateTime<Utc>, tz: Tz) -> Result<DateTime<Utc>> {
    let parsed = Cron::from_str(cron)
        .map_err(|e| anyhow!("invalid cron {:?}: {e}", cron))?;
    let local = from.with_timezone(&tz);
    let next = parsed
        .find_next_occurrence(&local, false)
        .map_err(|e| anyhow!("cron has no future match: {e}"))?;
    Ok(next.with_timezone(&Utc))
}

/// Compute the cron + next_fire_at for a one-shot `--at <iso>` add.
/// Returns (cron_string, next_fire_at_utc). The cron is uniquely
/// satisfied by `at` itself (minute, hour, day, month) so the one_shot
/// flag is what stops it from re-firing next year.
pub fn one_shot_cron(at_local: DateTime<Tz>) -> (String, DateTime<Utc>) {
    let cron = format!(
        "{} {} {} {} *",
        at_local.format("%M"),
        at_local.format("%-H"),
        at_local.format("%-d"),
        at_local.format("%-m"),
    );
    (cron, at_local.with_timezone(&Utc))
}

/// Set or clear the human-friendly title on an existing reminder.
/// Pass `Some("")` or `None` to clear. Returns the number of rows
/// updated (0 if the reminder doesn't exist).
pub async fn set_title(pool: &SqlitePool, id: i64, title: Option<&str>) -> Result<u64> {
    let stored: Option<&str> = title.filter(|t| !t.trim().is_empty());
    let res = sqlx::query("UPDATE reminders SET title = ?1 WHERE id = ?2")
        .bind(stored)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

/// Set or clear (`None`) a reminder's condition command (ADR-024). A new
/// command starts with no last evaluation; the mode stays (default
/// `while-true`). Clearing removes the mode and the state too. Returns the
/// rows updated (0: no such reminder).
pub async fn set_condition_cmd(pool: &SqlitePool, id: i64, cmd: Option<&str>) -> Result<u64> {
    let res = match cmd {
        Some(c) => sqlx::query(
            "UPDATE reminders SET condition_cmd = ?1, condition_mode = COALESCE(condition_mode, 'while-true'),
                    condition_state = CASE WHEN condition_cmd IS ?1 THEN condition_state ELSE NULL END,
                    condition_checked_at = CASE WHEN condition_cmd IS ?1 THEN condition_checked_at ELSE NULL END
              WHERE id = ?2",
        )
        .bind(c)
        .bind(id)
        .execute(pool)
        .await?,
        None => sqlx::query(
            "UPDATE reminders SET condition_cmd = NULL, condition_mode = NULL, condition_state = NULL,
                    condition_checked_at = NULL WHERE id = ?1",
        )
        .bind(id)
        .execute(pool)
        .await?,
    };
    Ok(res.rows_affected())
}

/// Set or clear (`None`) the fallback command of a skill-fire reminder.
/// Returns the rows updated (0: no such reminder, or a `--body` reminder,
/// which has no fallback).
pub async fn set_fallback_cmd(pool: &SqlitePool, id: i64, cmd: Option<&str>) -> Result<u64> {
    let res = sqlx::query("UPDATE reminders SET fallback_cmd = ?1 WHERE id = ?2 AND (system_prompt IS NOT NULL OR ?1 IS NULL)")
        .bind(cmd)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

/// Name the agent of skill-fire reminder `id` and who wrote its text
/// (ADR-049 C12, D12.3).
pub async fn set_agent(pool: &SqlitePool, id: i64, agent: &str, text_by: &str) -> Result<()> {
    sqlx::query("UPDATE reminders SET agent = ?2, text_by = ?3 WHERE id = ?1 AND system_prompt IS NOT NULL")
        .bind(id)
        .bind(agent)
        .bind(text_by)
        .execute(pool)
        .await?;
    Ok(())
}

/// Insert a reminder + its channel rows in a single transaction.
/// Returns the new reminder id.
#[allow(clippy::too_many_arguments)]
pub async fn insert_with_channels(
    pool: &SqlitePool,
    title: Option<&str>,
    body: &str,
    cron: &str,
    one_shot: bool,
    next_fire_at: DateTime<Utc>,
    channels: &[String],
    created_by: &str,
    system_prompt: Option<&str>,
    condition: Option<(&str, &str)>,
    // Seconds the watcher may run. None = the built-in default.
    condition_timeout_secs: Option<i64>,
    // Shell command whose stdout is delivered when a skill-fire gives up.
    fallback_cmd: Option<&str>,
) -> Result<i64> {
    if channels.is_empty() {
        bail!("at least one channel is required");
    }
    for c in channels {
        if !is_known_channel(c) {
            bail!(
                "unknown channel {:?}; supported: {}",
                c,
                KNOWN_CHANNELS.join(", ")
            );
        }
    }

    let now = Utc::now().to_rfc3339();
    let initial_status = if one_shot { "pending" } else { "active" };
    let mut tx = pool.begin().await?;
    let row: (i64,) = sqlx::query_as(
        "INSERT INTO reminders
            (title, body, cron, one_shot, status, next_fire_at, created_at, created_by, system_prompt,
             condition_cmd, condition_mode, condition_timeout_secs, fallback_cmd)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         RETURNING id",
    )
    .bind(title)
    .bind(body)
    .bind(cron)
    .bind(one_shot as i64)
    .bind(initial_status)
    .bind(next_fire_at.to_rfc3339())
    .bind(&now)
    .bind(created_by)
    .bind(system_prompt)
    .bind(condition.map(|(cmd, _)| cmd))
    .bind(condition.map(|(_, mode)| mode))
    .bind(condition_timeout_secs)
    .bind(fallback_cmd)
    .fetch_one(&mut *tx)
    .await
    .context("insert reminder")?;
    let id = row.0;

    for c in channels {
        sqlx::query(
            "INSERT INTO reminder_channels (reminder_id, channel, status, attempts)
             VALUES (?1, ?2, 'pending', 0)",
        )
        .bind(id)
        .bind(c)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(id)
}

/// All reminders ordered by next_fire_at, optionally including
/// terminal states.
pub async fn list_all(
    pool: &SqlitePool,
    include_fired: bool,
    include_cancelled: bool,
) -> Result<Vec<Reminder>> {
    let mut q = String::from(
        "SELECT id, title, body, cron, one_shot, status, next_fire_at,
                last_fired_at, paused_until, created_at, created_by,
                system_prompt, condition_cmd, condition_mode,
                condition_state, condition_checked_at, condition_timeout_secs,
                last_alerted_at, consecutive_failures, fallback_cmd, daily_session
           FROM reminders WHERE 1=1",
    );
    if !include_fired {
        q.push_str(" AND status != 'fired'");
    }
    if !include_cancelled {
        q.push_str(" AND status != 'cancelled'");
    }
    q.push_str(" ORDER BY COALESCE(next_fire_at, '9999') ASC, id ASC");

    let rows = sqlx::query(&q).fetch_all(pool).await?;
    Ok(rows.into_iter().map(row_to_reminder).collect())
}

pub async fn get(pool: &SqlitePool, id: i64) -> Result<Option<Reminder>> {
    load_reminder(pool, id).await
}

pub async fn channels_for(pool: &SqlitePool, reminder_id: i64) -> Result<Vec<ChannelRow>> {
    let rows = sqlx::query(
        "SELECT reminder_id, channel, status, attempts, last_error, last_attempt_at
           FROM reminder_channels WHERE reminder_id = ?1 ORDER BY channel ASC",
    )
    .bind(reminder_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| ChannelRow {
            reminder_id: r.get("reminder_id"),
            channel: r.get("channel"),
            status: r.get("status"),
            attempts: r.get("attempts"),
            last_error: r.try_get("last_error").ok(),
            last_attempt_at: r.try_get("last_attempt_at").ok(),
        })
        .collect())
}

/// Due reminders with channel rows, together with only their pending
/// channels. An empty channel list means the occurrence can be closed.
pub async fn due_with_channels(
    pool: &SqlitePool,
    now: DateTime<Utc>,
) -> Result<Vec<(Reminder, Vec<ChannelRow>)>> {
    let cutoff = now.to_rfc3339();
    let rems = sqlx::query(
        "SELECT id, body, cron, one_shot, status, next_fire_at,
                last_fired_at, paused_until, created_at, created_by,
                system_prompt, title, condition_cmd, condition_mode,
                condition_state, condition_checked_at, condition_timeout_secs,
                last_alerted_at, consecutive_failures, fallback_cmd, daily_session
           FROM reminders r
          WHERE status IN ('active', 'pending')
            AND next_fire_at IS NOT NULL
            AND next_fire_at <= ?1
            AND EXISTS (SELECT 1 FROM reminder_channels c WHERE c.reminder_id = r.id)
          ORDER BY next_fire_at ASC",
    )
    .bind(&cutoff)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rems.len());
    for r in rems {
        let reminder = row_to_reminder(r);
        let chans = sqlx::query(
            "SELECT reminder_id, channel, status, attempts, last_error, last_attempt_at
               FROM reminder_channels
              WHERE reminder_id = ?1 AND status = 'pending'
              ORDER BY channel ASC",
        )
        .bind(reminder.id)
        .fetch_all(pool)
        .await?;
        let chans: Vec<ChannelRow> = chans
            .into_iter()
            .map(|r| ChannelRow {
                reminder_id: r.get("reminder_id"),
                channel: r.get("channel"),
                status: r.get("status"),
                attempts: r.get("attempts"),
                last_error: r.try_get("last_error").ok(),
                last_attempt_at: r.try_get("last_attempt_at").ok(),
            })
            .collect();
        out.push((reminder, chans));
    }
    Ok(out)
}

/// Flip paused reminders whose `paused_until` has elapsed back to
/// `active`. Returns the number of rows resumed.
pub async fn auto_resume_paused(pool: &SqlitePool, now: DateTime<Utc>) -> Result<u64> {
    let res = sqlx::query(
        "UPDATE reminders
            SET status = 'active', paused_until = NULL
          WHERE status = 'paused'
            AND paused_until IS NOT NULL
            AND paused_until <= ?1",
    )
    .bind(now.to_rfc3339())
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// Outcome of one channel delivery attempt. `success=false` with a
/// non-None `msg_id` is meaningful: skill-fires preserve the
/// `skill-fire:xxx|fwd-err:yyy` identifier in `msg_id` even when the
/// per-channel forward failed, so history queries can still join the
/// fire to its session log while truthfully showing success=0.
pub struct FireOutcome<'a> {
    pub success: bool,
    pub msg_id: Option<&'a str>,
    pub error: Option<&'a str>,
}

/// Commit the start of an attempt on `channels` before the external
/// action (ADR-043 review H6). [`record_channel_fire`] clears it.
pub async fn begin_attempts(pool: &SqlitePool, reminder_id: i64, channels: &[String], at: DateTime<Utc>) -> Result<()> {
    let mut tx = pool.begin().await?;
    for ch in channels {
        sqlx::query(
            "UPDATE reminder_channels SET attempt_started_at = ?1
              WHERE reminder_id = ?2 AND channel = ?3 AND status = 'pending'",
        )
        .bind(at.to_rfc3339())
        .bind(reminder_id)
        .bind(ch)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Package S3: withdraw the started attempt of a channel whose delivery
/// waited at the send gate: nothing was attempted, so the channel stays
/// pending with no attempt counted and is not held as interrupted.
pub async fn withdraw_attempt(pool: &SqlitePool, reminder_id: i64, channel: &str) -> Result<()> {
    sqlx::query("UPDATE reminder_channels SET attempt_started_at = NULL WHERE reminder_id = ?1 AND channel = ?2 AND status = 'pending'")
        .bind(reminder_id)
        .bind(channel)
        .execute(pool)
        .await?;
    Ok(())
}

/// The pending channels of `reminder_id` whose last attempt started and
/// recorded no outcome: an earlier process stopped between the action and
/// its receipt. The tick lock serializes ticks, so no attempt of this tick
/// is among them.
pub async fn interrupted_channels(pool: &SqlitePool, reminder_id: i64) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT channel FROM reminder_channels
          WHERE reminder_id = ?1 AND status = 'pending' AND attempt_started_at IS NOT NULL
          ORDER BY channel",
    )
    .bind(reminder_id)
    .fetch_all(pool)
    .await?)
}

/// Hold an interrupted channel: `failed`, with [`INTERRUPTED_ATTEMPT`],
/// and an audit row. It is never attempted again automatically.
pub async fn hold_interrupted(pool: &SqlitePool, reminder_id: i64, channel: &str, at: DateTime<Utc>) -> Result<()> {
    let now = at.to_rfc3339();
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE reminder_channels SET status = 'failed', last_error = ?1, last_attempt_at = ?2
          WHERE reminder_id = ?3 AND channel = ?4 AND status = 'pending'",
    )
    .bind(INTERRUPTED_ATTEMPT)
    .bind(&now)
    .bind(reminder_id)
    .bind(channel)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO reminder_fires (reminder_id, fired_at, channel, success, msg_id, error)
         VALUES (?1, ?2, ?3, 0, NULL, ?4)",
    )
    .bind(reminder_id)
    .bind(&now)
    .bind(channel)
    .bind(INTERRUPTED_ATTEMPT)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Record the outcome of one channel attempt for one reminder. Updates
/// the `reminder_channels` row (success → `sent`; failure → bump
/// attempts and possibly flip to `failed`) and appends a
/// `reminder_fires` audit row.
pub async fn record_channel_fire(
    pool: &SqlitePool,
    reminder_id: i64,
    channel: &str,
    fired_at: DateTime<Utc>,
    outcome: FireOutcome<'_>,
) -> Result<()> {
    record_channel_fire_with_filing(pool, reminder_id, channel, fired_at, outcome, None).await
}

pub async fn record_channel_fire_with_filing(
    pool: &SqlitePool,
    reminder_id: i64,
    channel: &str,
    fired_at: DateTime<Utc>,
    outcome: FireOutcome<'_>,
    filing_slot: Option<&str>,
) -> Result<()> {
    let now = fired_at.to_rfc3339();
    let mut tx = pool.begin().await?;

    if outcome.success {
        sqlx::query(
            "UPDATE reminder_channels
                SET status = 'sent', last_attempt_at = ?1, last_error = NULL, attempt_started_at = NULL
              WHERE reminder_id = ?2 AND channel = ?3",
        )
        .bind(&now)
        .bind(reminder_id)
        .bind(channel)
        .execute(&mut *tx)
        .await?;
    } else {
        // Bump attempts; flip to `failed` when budget exhausted.
        sqlx::query(
            "UPDATE reminder_channels
                SET attempts = attempts + 1,
                    last_error = ?1,
                    last_attempt_at = ?2,
                    attempt_started_at = NULL,
                    status = CASE
                               WHEN attempts + 1 >= ?3 THEN 'failed'
                               ELSE 'pending'
                             END
              WHERE reminder_id = ?4 AND channel = ?5",
        )
        .bind(outcome.error.unwrap_or(""))
        .bind(&now)
        .bind(MAX_ATTEMPTS)
        .bind(reminder_id)
        .bind(channel)
        .execute(&mut *tx)
        .await?;
    }

    sqlx::query(
        "INSERT INTO reminder_fires
            (reminder_id, fired_at, channel, success, msg_id, error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(reminder_id)
    .bind(&now)
    .bind(channel)
    .bind(if outcome.success { 1 } else { 0 })
    .bind(outcome.msg_id)
    .bind(outcome.error)
    .execute(&mut *tx)
    .await?;

    if let Some(slot) = filing_slot {
        insert_series_filing(&mut *tx, reminder_id, slot).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Use up the retry budget of `channel` before a failure is recorded, so
/// [`record_channel_fire`] marks it failed: for a session start that only
/// the operator can fix (review of the first real run, M5), a retry fails
/// the same way.
pub async fn exhaust_attempts(pool: &SqlitePool, reminder_id: i64, channel: &str) -> Result<()> {
    sqlx::query("UPDATE reminder_channels SET attempts = MAX(attempts, ?1) WHERE reminder_id = ?2 AND channel = ?3")
        .bind(MAX_ATTEMPTS - 1)
        .bind(reminder_id)
        .bind(channel)
        .execute(pool)
        .await?;
    Ok(())
}

/// Stamp the alert-cooldown clock after delivering an outer-error ⚠.
pub async fn record_alerted(pool: &SqlitePool, reminder_id: i64) -> Result<()> {
    sqlx::query("UPDATE reminders SET last_alerted_at = ?1 WHERE id = ?2")
        .bind(Utc::now().to_rfc3339())
        .bind(reminder_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Count this occurrence as a failure and return the new streak length.
/// Called once per failed fire, not once per channel.
pub async fn bump_failure_streak(pool: &SqlitePool, reminder_id: i64) -> Result<i64> {
    let row: (i64,) = sqlx::query_as(
        "UPDATE reminders
            SET consecutive_failures = consecutive_failures + 1
          WHERE id = ?1
      RETURNING consecutive_failures",
    )
    .bind(reminder_id)
    .fetch_one(pool)
    .await?;
    Ok(row.0)
}

/// Clear the streak after a successful fire, so the next outage starts
/// its alert ladder from the top.
pub async fn clear_failure_streak(pool: &SqlitePool, reminder_id: i64) -> Result<()> {
    sqlx::query("UPDATE reminders SET consecutive_failures = 0 WHERE id = ?1")
        .bind(reminder_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Record a condition evaluation (ADR-024) in place on the reminder row.
pub async fn record_condition_eval(pool: &SqlitePool, reminder_id: i64, state: bool) -> Result<()> {
    sqlx::query(
        "UPDATE reminders
            SET condition_state = ?1, condition_checked_at = ?2
          WHERE id = ?3",
    )
    .bind(state as i64)
    .bind(Utc::now().to_rfc3339())
    .bind(reminder_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Advance the schedule after a GATED tick (ADR-024: condition said
/// don't fire). Recurring reminders move to the next cron match — the
/// missed occurrence is skipped by design, not fire-late'd. One-shots
/// stay due: they re-evaluate every tick until the condition turns true
/// ("fire as soon as X", the watch-a-command use case) or are cancelled.
pub async fn advance_after_gate(pool: &SqlitePool, reminder_id: i64) -> Result<()> {
    let reminder = load_reminder(pool, reminder_id)
        .await?
        .ok_or_else(|| anyhow!("reminder {reminder_id} vanished mid-gate"))?;
    if reminder.one_shot {
        return Ok(());
    }
    let tz = nucleus_tz();
    let next = next_match_utc(&reminder.cron, Utc::now(), tz)?;
    sqlx::query("UPDATE reminders SET next_fire_at = ?1 WHERE id = ?2")
        .bind(next.to_rfc3339())
        .bind(reminder_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Called after iterating through all of a reminder's pending channels
/// for this tick. If any channel rows are still `pending`, leave
/// `next_fire_at` alone (next tick retries). Once every channel has
/// reached a terminal state (`sent` or `failed`), either:
///   - one-shot: status='fired', next_fire_at=NULL
///   - recurring: recompute next_fire_at from cron, reset channel rows
///                to pending+0 for the next fire
///
/// Wrapped in a single transaction so the channel-reset is atomic with
/// the next_fire_at advance.
pub async fn advance_after_fire(pool: &SqlitePool, reminder_id: i64) -> Result<()> {
    let reminder = load_reminder(pool, reminder_id)
        .await?
        .ok_or_else(|| anyhow!("reminder {reminder_id} vanished mid-fire"))?;

    let pending_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM reminder_channels
          WHERE reminder_id = ?1 AND status = 'pending'",
    )
    .bind(reminder_id)
    .fetch_one(pool)
    .await?;

    let now = Utc::now().to_rfc3339();

    if pending_count > 0 {
        // Still channels to retry; next tick handles them. Don't
        // advance the schedule yet.
        return Ok(());
    }

    let mut tx = pool.begin().await?;

    if reminder.one_shot {
        sqlx::query(
            "UPDATE reminders
                SET status = 'fired', next_fire_at = NULL, last_fired_at = ?1
              WHERE id = ?2",
        )
        .bind(&now)
        .bind(reminder_id)
        .execute(&mut *tx)
        .await?;
    } else {
        let tz = nucleus_tz();
        let next = next_match_utc(&reminder.cron, Utc::now(), tz)?;
        sqlx::query(
            "UPDATE reminders
                SET next_fire_at = ?1, last_fired_at = ?2
              WHERE id = ?3",
        )
        .bind(next.to_rfc3339())
        .bind(&now)
        .bind(reminder_id)
        .execute(&mut *tx)
        .await?;

        // Reset every channel row for the next fire.
        sqlx::query(
            "UPDATE reminder_channels
                SET status = 'pending', attempts = 0, last_error = NULL, attempt_started_at = NULL
              WHERE reminder_id = ?1",
        )
        .bind(reminder_id)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(())
}

pub async fn cancel(pool: &SqlitePool, id: i64) -> Result<bool> {
    let res = sqlx::query(
        "UPDATE reminders
            SET status = 'cancelled', next_fire_at = NULL, cancel_recorded_at = ?2
          WHERE id = ?1 AND status IN ('active', 'pending', 'paused')",
    )
    .bind(id)
    .bind(Utc::now().to_rfc3339())
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn pause(
    pool: &SqlitePool,
    id: i64,
    until: Option<DateTime<Utc>>,
) -> Result<bool> {
    let res = sqlx::query(
        "UPDATE reminders
            SET status = 'paused', paused_until = ?1
          WHERE id = ?2 AND status IN ('active', 'pending')",
    )
    .bind(until.map(|d| d.to_rfc3339()))
    .bind(id)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn resume(pool: &SqlitePool, id: i64) -> Result<bool> {
    let Some(reminder) = load_reminder(pool, id).await? else {
        return Ok(false);
    };
    if reminder.status != "paused" {
        return Ok(false);
    }

    let tz = nucleus_tz();
    // Active vs pending depends on one_shot.
    let new_status = if reminder.one_shot { "pending" } else { "active" };
    // Recompute next_fire_at — the cron might've already passed during
    // the pause; we still want the next future match.
    let next = if reminder.one_shot {
        // For one-shot: if the original next_fire_at is still in the
        // future, keep it; otherwise the pause outlived the one-shot
        // window — fire-late policy says fire on next tick. Use now().
        match reminder
            .next_fire_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        {
            Some(d) if d.with_timezone(&Utc) > Utc::now() => d.with_timezone(&Utc),
            _ => Utc::now(),
        }
    } else {
        next_match_utc(&reminder.cron, Utc::now(), tz)?
    };

    sqlx::query(
        "UPDATE reminders
            SET status = ?1, paused_until = NULL, next_fire_at = ?2
          WHERE id = ?3",
    )
    .bind(new_status)
    .bind(next.to_rfc3339())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(true)
}

#[derive(Debug, Clone)]
pub struct FireLogRow {
    pub id: i64,
    pub reminder_id: i64,
    pub fired_at: String,
    pub channel: String,
    pub success: bool,
    pub msg_id: Option<String>,
    pub error: Option<String>,
}

pub async fn fire_history(
    pool: &SqlitePool,
    days: Option<i64>,
    channel: Option<&str>,
    reminder_id: Option<i64>,
) -> Result<Vec<FireLogRow>> {
    let mut q = String::from(
        "SELECT id, reminder_id, fired_at, channel, success, msg_id, error
           FROM reminder_fires WHERE 1=1",
    );
    let mut binds: Vec<String> = Vec::new();
    if let Some(d) = days {
        let cutoff = (Utc::now() - chrono::Duration::days(d)).to_rfc3339();
        q.push_str(" AND fired_at >= ?");
        binds.push(cutoff);
    }
    if let Some(c) = channel {
        q.push_str(" AND channel = ?");
        binds.push(c.to_string());
    }
    if let Some(rid) = reminder_id {
        q.push_str(" AND reminder_id = ?");
        binds.push(rid.to_string());
    }
    q.push_str(" ORDER BY fired_at DESC LIMIT 500");

    let mut query = sqlx::query(&q);
    for b in &binds {
        query = query.bind(b);
    }
    let rows = query.fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|r| FireLogRow {
            id: r.get("id"),
            reminder_id: r.get("reminder_id"),
            fired_at: r.get("fired_at"),
            channel: r.get("channel"),
            success: r.try_get::<i64, _>("success").unwrap_or(0) != 0,
            msg_id: r.try_get("msg_id").ok(),
            error: r.try_get("error").ok(),
        })
        .collect())
}

/// Idempotent seeding of `created_by = 'system'` reminders. Each seed is
/// identified by its title. A seed is inserted only when no system row with
/// that title exists in any status, so a cancelled system row is NOT
/// recreated (it stays cancelled until you delete it or re-add manually).
pub async fn seed_default_reminders(pool: &SqlitePool) -> Result<()> {
    seed_reminders(pool, DEFAULT_SEEDS).await
}

struct SeedRow {
    /// Stable identity of the seed. The body or prompt wording may change
    /// between releases; the title does not.
    title: &'static str,
    body: &'static str,
    system_prompt: Option<&'static str>,
    cron: &'static str,
    one_shot: bool,
    channels: &'static [&'static str],
    /// Opt into daily-session continuity (one claude session per day).
    daily_session: bool,
    /// ADR-024 condition watcher: (command, mode).
    condition: Option<(&'static str, &'static str)>,
    /// Also deliver to ntfy when it is configured on this machine (ADR-037):
    /// an alert about the WhatsApp bot itself must not depend on it.
    ntfy_when_configured: bool,
}

const DEFAULT_SEEDS: &[SeedRow] = &[
    // ADR-026 heartbeat: the standing "does anything need attention?"
    // sweep. Reply contract: HEARTBEAT_OK → delivery suppressed by the
    // worker.
    SeedRow {
        title: "heartbeat",
        body: "",
        system_prompt: Some(
            "Heartbeat sweep (ADR-026). Read ~/Documents/Obsidian/4-Areas/Nucleus/HEARTBEAT.md \
             and check each item cheaply — file reads and read-only Bash only; no outbound \
             actions, no mutations. Before reporting, read today's reminders diary \
             (memory/diaries/reminders/) for what earlier heartbeats already flagged: report \
             each item at most once per day unless its state has CHANGED since. If something \
             genuinely needs the operator's attention, reply with a short plain report \
             (2-6 lines, lead with the item). If nothing does, reply exactly: HEARTBEAT_OK",
        ),
        cron: "*/30 9-23 * * *",
        one_shot: false,
        channels: &[CHANNEL_WHATSAPP_DM],
        daily_session: true,
        condition: None,
        ntfy_when_configured: false,
    },
    // ADR-047 (the control plane on the homelab): the heartbeat's
    // deterministic half for the machine's services. Every 5 minutes
    // `tools/systemd/check.sh --alert` checks the Nucleus user units, the
    // system units the control plane needs (Tailscale, Caddy, the signer),
    // Syncthing and linger; it fires once when something goes down
    // (`change`), with the failing checks as evidence, and again only after
    // everything passed in between. On a machine without systemd (the Mac)
    // the check exits 1 and nothing fires. No claude session.
    SeedRow {
        title: "homelab-services",
        body: "⚠️ A service on the control plane is down (ADR-047). Run tools/systemd/check.sh on the homelab.",
        system_prompt: None,
        cron: "*/5 * * * *",
        one_shot: false,
        channels: &[CHANNEL_WHATSAPP_DM],
        daily_session: false,
        condition: Some(("tools/systemd/check.sh --alert", "change")),
        ntfy_when_configured: true,
    },
];

async fn seed_reminders(pool: &SqlitePool, seeds: &[SeedRow]) -> Result<()> {
    let tz = nucleus_tz();
    for seed in seeds {
        // Match any status, so a cancelled row blocks re-insertion.
        let existing: Option<(i64,)> = sqlx::query_as(
            "SELECT id FROM reminders
              WHERE created_by = 'system' AND title = ?1
              LIMIT 1",
        )
        .bind(seed.title)
        .fetch_optional(pool)
        .await?;
        if existing.is_some() {
            continue;
        }

        let next = next_match_utc(seed.cron, Utc::now(), tz)?;
        let mut channels: Vec<String> = seed.channels.iter().map(|s| s.to_string()).collect();
        if seed.ntfy_when_configured && nucleus_core::ntfy::NtfyConfig::from_env().is_some() {
            channels.push(CHANNEL_NTFY.to_string());
        }
        let id = insert_with_channels(
            pool,
            Some(seed.title),
            seed.body,
            seed.cron,
            seed.one_shot,
            next,
            &channels,
            "system",
            seed.system_prompt,
            seed.condition,
            None,
            None,
        )
        .await?;
        if seed.daily_session {
            sqlx::query("UPDATE reminders SET daily_session = 1 WHERE id = ?1")
                .bind(id)
                .execute(pool)
                .await?;
        }
        tracing::info!(
            id,
            title = seed.title,
            "reminders: seeded system reminder"
        );
    }
    Ok(())
}

// WhatsApp delivery goes through `nucleus_core::whatsapp_queue` (the queue
// table in memory/whatsapp.db that the bot drains; ADR-020 §5).

/// Enqueue at most once per `source`: the row is inserted only when no row
/// with the same `source` exists, in one statement, so two processes (or a
/// retry after a crash) cannot both enqueue. `source` is the caller's
/// idempotency key (for example `vault-check:<occurrence>`). Returns the new
/// row id, or `None` when a row for the key was already queued.
pub async fn enqueue_whatsapp_once(
    pool: &SqlitePool,
    target: &str,
    body: &str,
    source: &str,
) -> Result<Option<i64>> {
    let now = Utc::now().to_rfc3339();
    let row: Option<(i64,)> = sqlx::query_as(
        "INSERT INTO outbound_queue (target, body, source, enqueued_at, status, attempts)
         SELECT ?1, ?2, ?3, ?4, 'pending', 0
          WHERE NOT EXISTS (SELECT 1 FROM outbound_queue WHERE source = ?3)
         RETURNING id",
    )
    .bind(target)
    .bind(body)
    .bind(source)
    .bind(&now)
    .fetch_optional(pool)
    .await
    .context("enqueue outbound whatsapp (once)")?;
    Ok(row.map(|r| r.0))
}

/// Parse an `--at` string into a `DateTime<Tz>` localized to the
/// operator's timezone. Accepts `now` (case-insensitive: the current time,
/// so the reminder is due at the next tick), offset-aware RFC3339
/// ("…+00:00"), or a naive local timestamp ("2026-05-15T16:45:00")
/// interpreted as `NUCLEUS_TZ` for ergonomics.
pub fn parse_at(at: &str) -> Result<DateTime<Tz>> {
    parse_at_with_now(at, Utc::now())
}

/// [`parse_at`] with the current time passed in, so `now` is testable.
pub fn parse_at_with_now(at: &str, now: DateTime<Utc>) -> Result<DateTime<Tz>> {
    let tz = nucleus_tz();
    if at.trim().eq_ignore_ascii_case("now") {
        return Ok(now.with_timezone(&tz));
    }
    if let Ok(d) = DateTime::parse_from_rfc3339(at) {
        return Ok(d.with_timezone(&tz));
    }
    // Naive local fallback
    let naive = chrono::NaiveDateTime::parse_from_str(at, "%Y-%m-%dT%H:%M:%S")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(at, "%Y-%m-%dT%H:%M"))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(at, "%Y-%m-%d %H:%M:%S"))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(at, "%Y-%m-%d %H:%M"))
        .map_err(|_| {
            anyhow!(
                "--at must be `now`, RFC3339 with offset (e.g. 2026-05-14T16:45:00-03:00), or local ISO without offset"
            )
        })?;
    let local = tz
        .from_local_datetime(&naive)
        .single()
        .ok_or_else(|| anyhow!("ambiguous or non-existent local time {naive}"))?;
    Ok(local)
}

#[cfg(test)]
mod seed_tests {
    use super::*;

    async fn temp_pool(name: &str) -> SqlitePool {
        let dir = std::env::temp_dir().join(format!(
            "nucleus-seed-tests-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        open(&dir.join("reminders.db")).await.unwrap()
    }

    async fn system_rows(pool: &SqlitePool, title: &str) -> Vec<Reminder> {
        list_all(pool, true, true)
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.created_by == "system" && r.title.as_deref() == Some(title))
            .collect()
    }

    const TEST_SEEDS: &[SeedRow] = &[SeedRow {
        title: "test-seed",
        body: "synthetic seeded body",
        system_prompt: None,
        cron: "0 9 * * 1",
        one_shot: false,
        channels: &[CHANNEL_DISCORD_HOME],
        daily_session: false,
        condition: None,
        ntfy_when_configured: false,
    }];

    /// F-Q (takeover acceptance preparation): every status the store gives
    /// a reminder or a channel row (made through the store's own functions:
    /// a one-shot, a recurring one, paused, cancelled, fired; a channel
    /// pending, sent, failed) is one the return's applier accepts; the
    /// applier reads the store's one list, not a second one. Before, a
    /// one-shot reminder ("pending") was refused, so insert-as-new and
    /// apply-update failed for it.
    #[tokio::test]
    async fn f_q_the_applier_accepts_every_status_the_store_holds() {
        let pool = temp_pool("statuses").await;
        let due = Utc::now() + chrono::Duration::hours(1);
        let ch = vec!["discord-home".to_string()];
        insert_with_channels(&pool, None, "once", "", true, due, &ch, "test", None, None, None, None).await.unwrap();
        let rec = insert_with_channels(&pool, None, "weekly", "0 9 * * 1", false, due, &ch, "test", None, None, None, None).await.unwrap();
        let paused = insert_with_channels(&pool, None, "p", "0 9 * * 1", false, due, &ch, "test", None, None, None, None).await.unwrap();
        let cancelled = insert_with_channels(&pool, None, "c", "", true, due, &ch, "test", None, None, None, None).await.unwrap();
        let fired = insert_with_channels(&pool, None, "f", "", true, Utc::now() - chrono::Duration::minutes(1), &ch, "test", None, None, None, None).await.unwrap();
        pause(&pool, paused, None).await.unwrap();
        cancel(&pool, cancelled).await.unwrap();
        record_channel_fire(&pool, fired, "discord-home", Utc::now(), FireOutcome { success: true, msg_id: None, error: None }).await.unwrap();
        advance_after_fire(&pool, fired).await.unwrap();
        exhaust_attempts(&pool, rec, "discord-home").await.unwrap();
        let statuses: Vec<String> = sqlx::query_scalar("SELECT DISTINCT status FROM reminders").fetch_all(&pool).await.unwrap();
        for st in ["pending", "active", "paused", "cancelled", "fired"] {
            assert!(statuses.iter().any(|s| s == st), "the store made no {st:?} row: {statuses:?}");
        }
        for st in &statuses {
            assert!(REMINDER_STATUSES.contains(&st.as_str()), "{st:?} is not in REMINDER_STATUSES");
            let row = serde_json::json!({ "status": st }).as_object().unwrap().clone();
            nucleus_core::swarm::changes::check_state(&row, "status", REMINDER_STATUSES).unwrap();
        }
        let channels: Vec<String> = sqlx::query_scalar("SELECT DISTINCT status FROM reminder_channels").fetch_all(&pool).await.unwrap();
        for st in &channels {
            assert!(CHANNEL_STATUSES.contains(&st.as_str()), "{st:?} is not in CHANNEL_STATUSES ({channels:?})");
        }
        assert!(channels.len() >= 2, "{channels:?}");
        // Review of the fixes: the applier's own call sites, with the rows
        // the store made. A returning node's pending one-shot reminder and
        // its pending channel row apply on the primary: by the table's rule
        // (`apply_reminder`, `apply_with`) and as an exact decision. With a
        // literal list of statuses back in either place, these fail.
        use nucleus_core::swarm::changes::{Applier, ChangeRecord};
        use nucleus_core::swarm::compare::Op;
        use nucleus_core::swarm::rules::{rule_of, Rule};
        let row = |table: &'static str, by: Vec<(String, serde_json::Value)>| {
            let pool = pool.clone();
            async move {
                let mut c = pool.acquire().await.unwrap();
                nucleus_core::swarm::changes::select_row(&mut c, table, &by).await.unwrap().expect("the store's row")
            }
        };
        let once_id: i64 = sqlx::query_scalar("SELECT id FROM reminders WHERE status = 'pending' LIMIT 1").fetch_one(&pool).await.unwrap();
        let once = row("reminders", vec![("id".into(), serde_json::json!(once_id))]).await;
        assert_eq!(once["status"], "pending");
        let (cr, cc): (i64, String) = sqlx::query_as("SELECT reminder_id, channel FROM reminder_channels WHERE status = 'pending' LIMIT 1").fetch_one(&pool).await.unwrap();
        let channel = row("reminder_channels", vec![("reminder_id".into(), serde_json::json!(cr)), ("channel".into(), serde_json::json!(cc))]).await;
        let record = |id: &str, table: &str, key: serde_json::Map<String, serde_json::Value>, after: serde_json::Map<String, serde_json::Value>| ChangeRecord {
            transfer: None, id: id.into(), db: "reminders.db".into(), table: table.into(), op: Op::Insert, key, before: None, after: Some(after),
            for_agent: false, operator_only: false, dependencies: Vec::new(), origin: None, refs: Vec::new(), here: None, return_term: None, return_generation: 0, no_base: false, object_member: false,
        };
        for (n, exact) in [(1u32, false), (2, true)] {
            let d = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(d.path().join("memory")).unwrap();
            open(&d.path().join("memory/reminders.db")).await.unwrap().close().await;
            let mut r = once.clone();
            r.insert("id".into(), serde_json::json!(500 + n));
            let key = serde_json::json!({"id": 500 + n}).as_object().unwrap().clone();
            let rule = |t: &str| if exact { Rule::Exact } else { rule_of("reminders.db", t).unwrap().rule };
            ChangeApplier.apply(d.path(), &record(&format!("{:032x}", n), "reminders", key, r), rule("reminders")).await.unwrap_or_else(|e| panic!("a pending reminder (exact {exact}): {e}"));
            let mut c = channel.clone();
            c.insert("reminder_id".into(), serde_json::json!(500 + n));
            let key = serde_json::json!({"reminder_id": 500 + n, "channel": c["channel"].clone()}).as_object().unwrap().clone();
            ChangeApplier.apply(d.path(), &record(&format!("{:032x}", 100 + n), "reminder_channels", key, c), rule("reminder_channels")).await.unwrap_or_else(|e| panic!("a pending channel (exact {exact}): {e}"));
        }
    }

    /// Seeding twice inserts one row; the row starts active with a
    /// computed next fire time.
    #[tokio::test]
    async fn h6_an_attempt_interrupted_before_its_receipt_is_held_not_repeated() {
        // ADR-043 review H6: the external action succeeded, then the process
        // stopped before record_channel_fire. The channel row still says
        // pending with attempts = 0; the started attempt is the evidence.
        let pool = temp_pool("interrupted").await;
        let due = Utc::now() - chrono::Duration::minutes(1);
        let id = insert_with_channels(&pool, None, "dentist", "", true, due, &["calendar".to_string()], "test", None, None, None, None)
            .await
            .unwrap();
        begin_attempts(&pool, id, &["calendar".to_string()], due).await.unwrap();
        // (the invite is created here; the process stops before the receipt)
        assert_eq!(interrupted_channels(&pool, id).await.unwrap(), vec!["calendar".to_string()]);
        hold_interrupted(&pool, id, "calendar", Utc::now()).await.unwrap();
        let (status, err): (String, Option<String>) =
            sqlx::query_as("SELECT status, last_error FROM reminder_channels WHERE reminder_id = ?1").bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!(status, "failed", "held, never pending again");
        assert_eq!(err.as_deref(), Some(INTERRUPTED_ATTEMPT));
        let remaining = due_with_channels(&pool, Utc::now()).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].0.id, id);
        assert!(remaining[0].1.is_empty(), "nothing to deliver again");
        advance_after_fire(&pool, id).await.unwrap();
        let st: String = sqlx::query_scalar("SELECT status FROM reminders WHERE id = ?1").bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!(st, "fired");
        // A recorded outcome clears the mark: no hold for a finished attempt.
        let id2 = insert_with_channels(&pool, None, "b", "", true, due, &["calendar".to_string()], "test", None, None, None, None)
            .await
            .unwrap();
        begin_attempts(&pool, id2, &["calendar".to_string()], due).await.unwrap();
        record_channel_fire(&pool, id2, "calendar", Utc::now(), FireOutcome { success: false, msg_id: None, error: Some("timeout") })
            .await
            .unwrap();
        assert!(interrupted_channels(&pool, id2).await.unwrap().is_empty());
    }

    /// Package S3: a delivery that waited at the send gate withdraws its
    /// started attempt: the channel stays pending with no attempt counted
    /// and is not held as interrupted at the next tick.
    #[tokio::test]
    async fn a_delivery_that_waits_withdraws_its_attempt() {
        let pool = temp_pool("waits").await;
        let due = Utc::now() - chrono::Duration::minutes(1);
        let id = insert_with_channels(&pool, None, "x", "", true, due, &["ntfy".to_string()], "test", None, None, None, None).await.unwrap();
        begin_attempts(&pool, id, &["ntfy".to_string()], due).await.unwrap();
        withdraw_attempt(&pool, id, "ntfy").await.unwrap();
        assert!(interrupted_channels(&pool, id).await.unwrap().is_empty(), "not held");
        let (status, attempts): (String, i64) =
            sqlx::query_as("SELECT status, attempts FROM reminder_channels WHERE reminder_id = ?1").bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!((status.as_str(), attempts), ("pending", 0));
        assert_eq!(due_with_channels(&pool, Utc::now()).await.unwrap().len(), 1, "still due");
    }

    #[tokio::test]
    async fn seeding_is_idempotent() {
        let pool = temp_pool("idempotent").await;
        seed_reminders(&pool, TEST_SEEDS).await.unwrap();
        seed_reminders(&pool, TEST_SEEDS).await.unwrap();
        let rows = system_rows(&pool, "test-seed").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "active");
        assert!(rows[0].next_fire_at.is_some());
    }

    /// A cancelled system row is not recreated by a later seeding pass.
    #[tokio::test]
    async fn cancellation_is_sticky() {
        let pool = temp_pool("sticky").await;
        seed_reminders(&pool, TEST_SEEDS).await.unwrap();
        let id = system_rows(&pool, "test-seed").await[0].id;
        assert!(cancel(&pool, id).await.unwrap());
        seed_reminders(&pool, TEST_SEEDS).await.unwrap();
        let rows = system_rows(&pool, "test-seed").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "cancelled");
    }

    /// ADR-044: a cancel records when it happened (the action list and the
    /// check of "I cancelled the reminder" read it); a second cancel does
    /// not move it.
    #[tokio::test]
    async fn cancel_records_its_time() {
        let pool = temp_pool("cancel-time").await;
        seed_reminders(&pool, TEST_SEEDS).await.unwrap();
        let id = system_rows(&pool, "test-seed").await[0].id;
        let before = Utc::now();
        assert!(cancel(&pool, id).await.unwrap());
        let at: Option<String> = sqlx::query_scalar("SELECT cancel_recorded_at FROM reminders WHERE id = ?1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let at = DateTime::parse_from_rfc3339(&at.expect("recorded")).unwrap().with_timezone(&Utc);
        assert!(at >= before - chrono::Duration::seconds(1));
        assert!(!cancel(&pool, id).await.unwrap(), "already cancelled");
    }

    /// The default seed set is the ADR-026 heartbeat only, with its
    /// daily-session flag applied.
    #[tokio::test]
    async fn default_seeds_are_the_heartbeat_and_the_homelab_services_watch() {
        let pool = temp_pool("defaults").await;
        seed_default_reminders(&pool).await.unwrap();
        let all: Vec<Reminder> = list_all(&pool, true, true)
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.created_by == "system")
            .collect();
        assert_eq!(all.len(), 2);
        let by = |t: &str| all.iter().find(|r| r.title.as_deref() == Some(t)).unwrap_or_else(|| panic!("no {t}"));
        assert!(by("heartbeat").daily_session);
        let svc = by("homelab-services");
        assert_eq!(svc.condition_cmd.as_deref(), Some("tools/systemd/check.sh --alert"));
        assert_eq!(svc.condition_mode.as_deref(), Some("change"));
        assert!(svc.system_prompt.is_none(), "deterministic: no claude session");
        assert!(!svc.daily_session);
        // Seeding again adds nothing.
        seed_default_reminders(&pool).await.unwrap();
        assert_eq!(list_all(&pool, true, true).await.unwrap().iter().filter(|r| r.created_by == "system").count(), 2);
    }
}

#[cfg(test)]
mod parse_at_tests {
    use super::*;

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-05-14T19:45:30Z").unwrap().with_timezone(&Utc)
    }

    /// `now` in any case resolves to the given current time, so the one-shot
    /// is due at the next tick.
    #[test]
    fn now_is_the_current_time() {
        for s in ["now", "NOW", "Now", " now "] {
            let at = parse_at_with_now(s, fixed_now()).unwrap();
            assert_eq!(at.with_timezone(&Utc), fixed_now(), "{s:?}");
        }
    }

    #[test]
    fn rfc3339_still_parses() {
        let at = parse_at_with_now("2026-05-14T16:45:00-03:00", fixed_now()).unwrap();
        assert_eq!(at.with_timezone(&Utc).to_rfc3339(), "2026-05-14T19:45:00+00:00");
    }

    #[test]
    fn naive_local_still_parses_and_garbage_is_rejected() {
        let tz = nucleus_tz();
        let at = parse_at_with_now("2026-05-14T16:45", fixed_now()).unwrap();
        let expected = tz
            .from_local_datetime(
                &chrono::NaiveDateTime::parse_from_str("2026-05-14T16:45", "%Y-%m-%dT%H:%M").unwrap(),
            )
            .single()
            .unwrap();
        assert_eq!(at, expected);
        assert!(parse_at_with_now("nowish", fixed_now()).is_err());
        assert!(parse_at_with_now("tomorrow", fixed_now()).is_err());
    }
}

// ── ADR-049 S10: the return of a node ───────────────────────────────────────

/// The write function of reminders.db for a returning node's change records
/// (registered by the binary). `reminders`: a fired or cancelled reminder
/// stays so, the later next fire time (a slot of the reminder's schedule)
/// wins with its fire time (so the primary does not fire again what the
/// returning node fired), a reminder
/// only the returning node created is added, with a new id when the primary
/// used its id for another reminder (D-S10.1). `reminder_fires` (both kept)
/// and `reminder_channels` (sent stays sent) through the generic apply.
/// Applying a record changes rows only; the tick fires as always.
pub struct ChangeApplier;

const TERMINAL: &[&str] = &["fired", "cancelled"];

/// Every status a reminder row can hold: the store's one list (a one-shot
/// starts `pending`, a recurring one `active`; `paused`; the terminal ones).
/// F-Q: the return's applier reads this list, never a second one.
pub const REMINDER_STATUSES: &[&str] = &["pending", "active", "paused", "fired", "cancelled"];
/// Every status a reminder's channel row can hold.
pub const CHANNEL_STATUSES: &[&str] = &["pending", "sent", "failed"];

#[async_trait::async_trait]
impl nucleus_core::swarm::changes::Applier for ChangeApplier {
    fn db(&self) -> &'static str {
        "reminders.db"
    }

    fn final_state(&self, table: &str, row: &serde_json::Map<String,serde_json::Value>) -> bool {
        let status=row.get("status").and_then(|v|v.as_str()).unwrap_or_default();
        match table { "reminders" => TERMINAL.contains(&status), "reminder_channels" => matches!(status,"sent"|"failed"), _ => false }
    }

    fn floor(&self,table:&str,before:Option<&serde_json::Map<String,serde_json::Value>>,after:Option<&serde_json::Map<String,serde_json::Value>>)->std::result::Result<(),String> {
        let text=|row:&serde_json::Map<String,serde_json::Value>,column:&str|row.get(column).and_then(|v|v.as_str()).map(String::from);
        nucleus_core::swarm::changes::terminal_floor(self.db(),table,before,after,&|r|self.final_state(table,r))?;
        if table=="reminders" {
            if let Some(before)=before.filter(|r|text(r,"last_fired_at").is_some()) {
                let advanced=after.is_some_and(|r|text(r,"last_fired_at").is_some() && text(r,"next_fire_at")>=text(before,"next_fire_at"));
                if !advanced {return Err("terminal-state floor: a recorded reminder fire and its next schedule slot cannot be rewound or deleted".into());}
            }
        }
        Ok(())
    }

    async fn apply(
        &self,
        ws: &Path,
        rec: &nucleus_core::swarm::changes::ChangeRecord,
        rule: nucleus_core::swarm::rules::Rule,
    ) -> std::result::Result<nucleus_core::swarm::changes::Applied, String> {
        let pool = open(&ws.join("memory/reminders.db")).await.map_err(|e| format!("{e:#}"))?;
        let r = if rule == nucleus_core::swarm::rules::Rule::Exact {
            nucleus_core::swarm::changes::apply_with_floor(&pool,rec,rule,&|row| {
                nucleus_core::swarm::changes::check_state(row,"status",if rec.table=="reminders" {REMINDER_STATUSES} else {CHANNEL_STATUSES})
            },&|before,after| self.floor(&rec.table,before,after)).await
        } else if rec.table == "reminders" {
            apply_reminder(&pool, rec).await
        } else {
            nucleus_core::swarm::changes::apply_with(&pool, rec, rule, &|row| {
                nucleus_core::swarm::changes::check_state(row, "status", CHANNEL_STATUSES)
            })
            .await
        };
        pool.close().await;
        r
    }
}

async fn apply_reminder(pool: &SqlitePool, rec: &nucleus_core::swarm::changes::ChangeRecord) -> std::result::Result<nucleus_core::swarm::changes::Applied, String> {
    use nucleus_core::swarm::changes::{insert_row, select_row, update_row, Applied};
    use nucleus_core::swarm::compare::Op;
    use serde_json::Value;
    let err = |e: sqlx::Error| format!("{e}");
    if rec.after.is_none() || rec.op == Op::Delete {
        return Ok(Applied::Already);
    }
    let mut rec = rec.clone();
    nucleus_core::swarm::changes::check_state(rec.after.as_ref().unwrap(), "status", REMINDER_STATUSES)?;
    if rec.after.as_ref().and_then(|a| a.get("body")).and_then(|v| v.as_str()).is_none() {
        return Err("a reminder without a body".into());
    }
    let mut conn = pool.acquire().await.map_err(err)?;
    nucleus_core::swarm::forward::record_writes(&mut conn, &rec.id, "swarm-change").await.map_err(err)?;
    // ADR-049 fix round of S10, H5: the reminder's identity from its origin.
    nucleus_core::swarm::changes::ensure_origins(&mut conn).await.map_err(err)?;
    let mem_dir = pool.connect_options().get_filename().parent().map(Path::to_path_buf);
    let identity = nucleus_core::swarm::changes::prepare(&mut conn, mem_dir.as_deref(), &mut rec, Some("id")).await?;
    let after = rec.after.clone().unwrap_or_default();
    let rec = &rec;
    let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('reminders')").fetch_all(&mut *conn).await.map_err(err)?;
    let names: Vec<&str> = cols.iter().map(String::as_str).collect();
    nucleus_core::swarm::changes::check_columns(rec,&names)?;
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await.map_err(err)?;
    if let Some(done) = nucleus_core::swarm::changes::stored_outcome(&mut conn, &rec.id).await.map_err(err)? {
        let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
        return Ok(done);
    }
    let r: std::result::Result<Applied, String> = async {
        let id = rec.key.get("id").cloned().unwrap_or(Value::Null);
        let by = vec![("id".to_string(), id.clone())];
        let existing = select_row(&mut conn, "reminders", &by).await.map_err(err)?;
        let s = |m: &serde_json::Map<String, Value>, c: &str| m.get(c).and_then(|v| v.as_str()).map(String::from);
        match existing {
            // A reminder whose origin is this node (or one applied here
            // before) that this node removed since: not brought back.
            None if identity => Ok(Applied::Already),
            None => {
                insert_row(&mut conn, "reminders", &after, &names, None).await.map_err(err)?;
                Ok(Applied::Applied)
            }
            // Another reminder under this id on the primary (D-S10.1).
            Some(row) if !identity && (s(&row, "created_at") != s(&after, "created_at") || s(&row, "body") != s(&after, "body")) => {
                let new = insert_row(&mut conn, "reminders", &after, &names, Some("id")).await.map_err(err)?;
                let old = match &id {
                    Value::String(x) => x.clone(),
                    other => other.to_string(),
                };
                Ok(Applied::NewId { old, new: new.to_string() })
            }
            Some(row) => {
                let mut merged = serde_json::Map::new();
                let later = |a: Option<String>, b: Option<String>| match (a, b) {
                    (Some(x), Some(y)) => Some(if x >= y { x } else { y }),
                    (x, y) => x.or(y),
                };
                // Fix round of S10, M1: no order uses a clock reading of two
                // machines. A fire advances `next_fire_at` to the next slot of
                // the reminder's own schedule; the later slot wins (the
                // primary does not fire again what the returning node fired).
                let fired_later = s(&after, "next_fire_at").is_some() && s(&after, "next_fire_at") > s(&row, "next_fire_at");
                if fired_later {
                    merged.insert("last_fired_at".into(), Value::from(s(&after, "last_fired_at")));
                    if let Some(n) = later(s(&row, "next_fire_at"), s(&after, "next_fire_at")) {
                        merged.insert("next_fire_at".into(), Value::from(n));
                    }
                }
                let st = s(&after, "status").unwrap_or_default();
                if TERMINAL.contains(&st.as_str()) && !TERMINAL.contains(&s(&row, "status").unwrap_or_default().as_str()) {
                    merged.insert("status".into(), Value::from(st));
                    for c in ["cancelled_on", "next_fire_at"] {
                        if let Some(v) = after.get(c) {
                            merged.insert(c.into(), v.clone());
                        }
                    }
                }
                if merged.is_empty() {
                    return Ok(Applied::Already);
                }
                update_row(&mut conn, "reminders", &merged, &names, &by).await.map_err(err)?;
                Ok(Applied::Applied)
            }
        }
    }
    .await;
    match &r {
        Ok(a) => {
            if !identity {
                let local = match a {
                    Applied::NewId { new, .. } => Some(serde_json::Map::from_iter([("id".to_string(), Value::from(new.parse::<i64>().unwrap_or(0)))])),
                    Applied::Applied => Some(rec.key.clone()),
                    _ => None,
                };
                if let (Some(local), Some(o)) = (local, rec.origin.as_ref()) {
                    if rec.here.as_deref() != Some(o.node.as_str()) {
                        nucleus_core::swarm::changes::record_origin(&mut conn, "reminders", &local, o, &rec.id).await.map_err(err)?;
                    }
                }
            }
            nucleus_core::swarm::changes::store_outcome(&mut conn, &rec.id, a).await.map_err(err)?;
            sqlx::query("COMMIT").execute(&mut *conn).await.map_err(err)?;
        }
        Err(_) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
        }
    }
    r
}

#[cfg(test)]
mod s10_tests {
    //! ADR-049 S10: a returning node's reminder records.
    use super::*;
    use nucleus_core::swarm::changes::{Applied, Applier, ChangeRecord};
    use nucleus_core::swarm::compare::Op;
    use serde_json::json;

    fn rec(op: Op, id: i64, after: serde_json::Value) -> ChangeRecord {
        ChangeRecord {
            transfer: None,
            id: format!("{:032x}", id as u128 * 7919 + after.to_string().len() as u128),
            db: "reminders.db".into(),
            table: "reminders".into(),
            op,
            key: serde_json::from_value(json!({ "id": id })).unwrap(),
            before: None,
            after: Some(serde_json::from_value(after).unwrap()),
            for_agent: false,
            operator_only: false,
            dependencies: Vec::new(),
            origin: None,
            refs: Vec::new(),
            here: None,
            return_term: None, return_generation: 0,
            no_base: false,
            object_member: false,
        }
    }

    async fn ws_with(rows: &[&str]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let pool = open(&d.path().join("memory/reminders.db")).await.unwrap();
        for r in rows {
            sqlx::query(r).execute(&pool).await.unwrap();
        }
        pool.close().await;
        d
    }

    async fn one(d: &Path, q: &str) -> (String, Option<String>, Option<String>) {
        let pool = open(&d.join("memory/reminders.db")).await.unwrap();
        let r = sqlx::query_as(q).fetch_one(&pool).await.unwrap();
        pool.close().await;
        r
    }

    const RULE: nucleus_core::swarm::rules::Rule = nucleus_core::swarm::rules::Rule::LaterState(nucleus_core::swarm::rules::Order::Reminder);

    /// A reminder that is still due on the primary and that the returning
    /// node fired: the primary takes the later fire time and the later next
    /// fire time, so its tick does not fire it again; nothing is fired by
    /// the apply.
    #[tokio::test]
    async fn a_reminder_fired_on_the_returning_node_does_not_fire_again() {
        let d = ws_with(&["INSERT INTO reminders (id, body, cron, status, next_fire_at, created_at) VALUES (5, 'b', '0 9 * * *', 'active', '2026-11-20T09:00:00-03:00', '2026-11-01T00:00:00Z')"]).await;
        let after = json!({"id": 5, "body": "b", "cron": "0 9 * * *", "status": "active", "next_fire_at": "2026-11-21T09:00:00-03:00", "last_fired_at": "2026-11-20T09:00:10-03:00", "created_at": "2026-11-01T00:00:00Z"});
        assert_eq!(ChangeApplier.apply(d.path(), &rec(Op::Update, 5, after.clone()), RULE).await, Ok(Applied::Applied));
        let (status, next, last) = one(d.path(), "SELECT status, next_fire_at, last_fired_at FROM reminders WHERE id = 5").await;
        assert_eq!((status.as_str(), next.as_deref(), last.as_deref()), ("active", Some("2026-11-21T09:00:00-03:00"), Some("2026-11-20T09:00:10-03:00")));
        // The same record again: its stored outcome (fix round of S10, H2),
        // one effect.
        assert_eq!(ChangeApplier.apply(d.path(), &rec(Op::Update, 5, after), RULE).await, Ok(Applied::Applied));
        assert_eq!(one(d.path(), "SELECT status, next_fire_at, last_fired_at FROM reminders WHERE id = 5").await.1.as_deref(), Some("2026-11-21T09:00:00-03:00"));
    }

    /// A reminder the returning node cancelled is cancelled; one the primary
    /// cancelled stays cancelled whatever the returning node has.
    #[tokio::test]
    async fn a_cancelled_reminder_stays_cancelled() {
        let d = ws_with(&[
            "INSERT INTO reminders (id, body, status, next_fire_at, created_at) VALUES (1, 'a', 'active', '2026-11-20T09:00:00Z', 'c1')",
            "INSERT INTO reminders (id, body, status, created_at) VALUES (2, 'b', 'cancelled', 'c2')",
        ])
        .await;
        ChangeApplier.apply(d.path(), &rec(Op::Update, 1, json!({"id": 1, "body": "a", "status": "cancelled", "created_at": "c1"})), RULE).await.unwrap();
        ChangeApplier.apply(d.path(), &rec(Op::Update, 2, json!({"id": 2, "body": "b", "status": "active", "created_at": "c2"})), RULE).await.unwrap();
        assert_eq!(one(d.path(), "SELECT status, NULL, NULL FROM reminders WHERE id = 1").await.0, "cancelled");
        assert_eq!(one(d.path(), "SELECT status, NULL, NULL FROM reminders WHERE id = 2").await.0, "cancelled");
    }

    /// D-S10.1: a reminder created on the returning node under an id the
    /// primary used for another reminder is added with a new id, and the
    /// answer carries the mapping; a malformed status is refused.
    #[tokio::test]
    async fn a_colliding_reminder_gets_a_new_id() {
        let d = ws_with(&["INSERT INTO reminders (id, body, status, created_at) VALUES (7, 'primary', 'active', 'p')"]).await;
        let r = ChangeApplier.apply(d.path(), &rec(Op::Insert, 7, json!({"id": 7, "body": "returning", "status": "active", "created_at": "r"})), RULE).await;
        assert_eq!(r, Ok(Applied::NewId { old: "7".into(), new: "8".into() }));
        assert_eq!(one(d.path(), "SELECT body, NULL, NULL FROM reminders WHERE id = 8").await.0, "returning");
        assert_eq!(one(d.path(), "SELECT body, NULL, NULL FROM reminders WHERE id = 7").await.0, "primary");
        let bad = ChangeApplier.apply(d.path(), &rec(Op::Insert, 9, json!({"id": 9, "body": "x", "status": "weird", "created_at": "r"})), RULE).await;
        assert!(bad.unwrap_err().contains("weird"));
    }
}

#[cfg(test)]
mod s10_fix_tests {
    //! ADR-049 fix round of S10: H1 (a child row of a reminder that got a new
    //! id on the primary follows it) and "fired stays fired".
    use super::*;
    use nucleus_core::swarm::changes::{Applied, Applier, ChangeRecord, Ident, Origin, RefVal};
    use nucleus_core::swarm::compare::Op;
    use serde_json::json;

    fn rec(id: &str, table: &str, op: Op, key: serde_json::Value, after: serde_json::Value) -> ChangeRecord {
        ChangeRecord {
            transfer: None,
            id: id.into(),
            db: "reminders.db".into(),
            table: table.into(),
            op,
            key: serde_json::from_value(key).unwrap(),
            before: None,
            after: Some(serde_json::from_value(after).unwrap()),
            for_agent: false,
            operator_only: false,
            dependencies: Vec::new(),
            origin: None,
            refs: Vec::new(),
            here: Some("node-q@0".into()),
            return_term: None, return_generation: 0,
            no_base: false,
            object_member: false,
        }
    }

    async fn ws_with(rows: &[&str]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let pool = open(&d.path().join("memory/reminders.db")).await.unwrap();
        for r in rows {
            sqlx::query(r).execute(&pool).await.unwrap();
        }
        pool.close().await;
        d
    }

    /// The review's H1 timeline: the returning node's reminder 7 collides
    /// with the primary's reminder 7 and becomes 8; its channel row (sent)
    /// names reminder 7 as the returning node's row and lands on 8; the
    /// primary's reminder 7 keeps its own pending channel.
    #[tokio::test]
    async fn h1_a_child_row_follows_its_reminder_to_its_new_id() {
        let d = ws_with(&[
            "INSERT INTO reminders (id, body, status, next_fire_at, created_at) VALUES (7, 'q own', 'active', '2026-11-21T09:00:00Z', 'cq')",
            "INSERT INTO reminder_channels (reminder_id, channel, status, attempts) VALUES (7, 'whatsapp-dm', 'pending', 0)",
        ])
        .await;
        let rule = |t: &str| nucleus_core::swarm::rules::rule_of("reminders.db", t).unwrap().rule;
        let mut r = rec(&"2a".repeat(16), "reminders", Op::Insert, json!({"id": 7}), json!({"id": 7, "body": "p own", "status": "fired", "created_at": "cp"}));
        r.origin = Some(Origin { node: "node-p@0".into(), key: r.key.clone() });
        assert_eq!(ChangeApplier.apply(d.path(), &r, rule("reminders")).await, Ok(Applied::NewId { old: "7".into(), new: "8".into() }));
        let mut c = rec(&"2b".repeat(16), "reminder_channels", Op::Insert, json!({"reminder_id": 7, "channel": "whatsapp-dm"}), json!({"reminder_id": 7, "channel": "whatsapp-dm", "status": "sent", "attempts": 1}));
        c.origin = Some(Origin { node: "node-p@0".into(), key: c.key.clone() });
        c.refs = vec![RefVal { column: "reminder_id".into(), target_db: "reminders.db".into(), target_table: "reminders".into(), idents: vec![Ident::Node { node: "node-p@0".into(), key: json!(7) }] }];
        ChangeApplier.apply(d.path(), &c, rule("reminder_channels")).await.unwrap();
        let pool = open(&d.path().join("memory/reminders.db")).await.unwrap();
        let rows: Vec<(i64, String)> = sqlx::query_as("SELECT reminder_id, status FROM reminder_channels ORDER BY reminder_id").fetch_all(&pool).await.unwrap();
        pool.close().await;
        assert_eq!(rows, vec![(7, "pending".to_string()), (8, "sent".to_string())]);
    }

    /// A one-shot reminder the returning node fired is fired on the primary
    /// (the primary's `next_fire_at` would fire it again).
    #[tokio::test]
    async fn a_fired_reminder_stays_fired() {
        let d = ws_with(&["INSERT INTO reminders (id, body, one_shot, status, next_fire_at, created_at) VALUES (3, 'b', 1, 'active', '2026-11-20T09:00:00Z', 'c')"]).await;
        let rule = nucleus_core::swarm::rules::rule_of("reminders.db", "reminders").unwrap().rule;
        let r = rec(&"2c".repeat(16), "reminders", Op::Update, json!({"id": 3}), json!({"id": 3, "body": "b", "one_shot": 1, "status": "fired", "next_fire_at": null, "created_at": "c"}));
        ChangeApplier.apply(d.path(), &r, rule).await.unwrap();
        let pool = open(&d.path().join("memory/reminders.db")).await.unwrap();
        let s: String = sqlx::query_scalar("SELECT status FROM reminders WHERE id = 3").fetch_one(&pool).await.unwrap();
        pool.close().await;
        assert_eq!(s, "fired");
    }
}

/// Record that the fire of `reminder_id` for `slot` (local day) reached the
/// operator. Recording the same slot again keeps the first row.
#[cfg(test)]
pub async fn record_series_filing(pool: &SqlitePool, reminder_id: i64, slot: &str) -> Result<()> {
    insert_series_filing(pool, reminder_id, slot).await
}

async fn insert_series_filing<'a>(
    db: impl sqlx::SqliteExecutor<'a>,
    reminder_id: i64,
    slot: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT OR IGNORE INTO series_filings(reminder_id, slot, recorded_at) VALUES (?, ?, ?)",
    )
    .bind(reminder_id)
    .bind(slot)
    .bind(Utc::now().to_rfc3339())
    .execute(db)
    .await?;
    Ok(())
}

/// Recorded fires whose series are not yet filed in the ledger, oldest first.
pub async fn pending_series_filings(pool: &SqlitePool) -> Result<Vec<(i64, String, i64)>> {
    Ok(sqlx::query_as(
        "SELECT reminder_id, slot, attempts FROM series_filings
         WHERE filed_at IS NULL ORDER BY recorded_at, reminder_id",
    )
    .fetch_all(pool)
    .await?)
}

pub async fn finish_series_filing(
    pool: &SqlitePool,
    reminder_id: i64,
    slot: &str,
    error: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "UPDATE series_filings
         SET attempts = attempts + 1,
             filed_at = CASE WHEN ?3 IS NULL THEN ?4 ELSE NULL END,
             last_error = ?3
         WHERE reminder_id = ?1 AND slot = ?2",
    )
    .bind(reminder_id)
    .bind(slot)
    .bind(error)
    .bind(Utc::now().to_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}


#[cfg(test)]
mod migration_history_tests {
    use super::*;
    use nucleus_core::migrate::{Migration, Step, migrate_steps};

    #[tokio::test]
    async fn upgrades_both_meanings_of_version_nine() {
        let legacy_cancel_time = Migration {
            version: 9,
            name: "cancel-time",
            step: Step::Sql("ALTER TABLE reminders ADD COLUMN cancel_recorded_at TEXT"),
        };
        for from_main in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("reminders.db");
            let pool = nucleus_core::db::open(&path).await.unwrap();
            if from_main {
                migrate_steps(&pool, &MIGRATIONS[..9]).await.unwrap();
                record_series_filing(&pool, 1, "2026-01-01").await.unwrap();
            } else {
                migrate_steps(&pool, &MIGRATIONS[..8]).await.unwrap();
                migrate_steps(&pool, std::slice::from_ref(&legacy_cancel_time)).await.unwrap();
                migrate_steps(&pool, &MIGRATIONS[9..11]).await.unwrap();
            }
            sqlx::query("INSERT INTO reminders (id, body, status, created_at) VALUES (1, 'Example', 'cancelled', '2026-01-01')")
                .execute(&pool).await.unwrap();
            if !from_main {
                sqlx::query("UPDATE reminders SET cancel_recorded_at = '2026-01-02' WHERE id = 1")
                    .execute(&pool).await.unwrap();
            }
            pool.close().await;

            let pool = open(&path).await.unwrap();
            let row: (String, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
                "SELECT body, cancel_recorded_at, agent, text_by FROM reminders WHERE id = 1",
            ).fetch_one(&pool).await.unwrap();
            assert_eq!(row, ("Example".into(), (!from_main).then(|| "2026-01-02".into()), None, None));
            let filings: i64 = sqlx::query_scalar("SELECT count(*) FROM series_filings")
                .fetch_one(&pool).await.unwrap();
            assert_eq!(filings, i64::from(from_main));
            let name: String = sqlx::query_scalar("SELECT name FROM schema_migrations WHERE version = 9")
                .fetch_one(&pool).await.unwrap();
            assert_eq!(name, "series-filings");
            assert_eq!(nucleus_core::migrate::migrate(&pool, &SCHEMA).await.unwrap(), 0);
        }
    }
}


#[cfg(test)]
mod migration_shape_tests {
    use super::*;

    #[tokio::test]
    async fn cancel_repair_rejects_lookalike_columns_and_tables() {
        for (ddl, name) in [
            ("ALTER TABLE reminders ADD COLUMN cancel_recorded_at INTEGER", "reminders.cancel_recorded_at"),
            ("DROP TABLE series_filings; CREATE TABLE series_filings (slot INTEGER PRIMARY KEY)", "series_filings"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let pool = nucleus_core::db::open(&dir.path().join("scratch.db")).await.unwrap();
            nucleus_core::migrate::migrate_steps(&pool, &MIGRATIONS[..11]).await.unwrap();
            sqlx::raw_sql(ddl).execute(&pool).await.unwrap();
            let err = nucleus_core::migrate::migrate(&pool, &SCHEMA).await.unwrap_err();
            assert!(format!("{err:#}").contains(name), "{err:#}");
        }
    }
}
