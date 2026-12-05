//! `memory/work.db` (ADR-036): events, pipeline runs, the run threads,
//! the stage log, and the collaborator cache.
//!
//! Every write goes through this module, inside the `nucleus` binary. A
//! stage change is one `BEGIN IMMEDIATE` transaction whose `WHERE` clause
//! re-checks the stage it moves from ([`advance`]), so two ticks (or a tick
//! and the dashboard) can never both move the same run.

use super::event::{Event, NewEvent};
use super::run_state::RunState;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use sqlx::{Row, SqlitePool};
use std::path::{Path, PathBuf};

mod items;
mod runs;
pub mod v25;
pub use runs::*;
pub use items::{
    record_takeover_join,
    add_review, advance_item, check_plan, claim_item_check, claim_item_collect, record_conflict, record_join, set_integration, gate_facts, add_independent_review, record_review, record_secrets, record_tests, review_refused, start_fix_round, GateFacts, claim_push_intent, put_rejoin_intent, rejoin_intent, record_rejoin, RejoinIntent, put_join_intent, join_intent, abandon_join_intent, JoinIntent, cleanup_progress, cleanup_state, terminal_since, claim_item_slot, return_collect_claim, cleanup_candidates, release_item_claim, start_item, insert_plan_items, integration, item, item_deps,
    item_transitions, items, reviews, Item, ItemTransition, NewItem, RunIntegration,
    RunReview,
};

/// The whole work.db schema. One version: the feature was never deployed
/// before its review rounds, so the intermediate versions were collapsed.
///
/// - `events`: one row per `(source, external_id)`; `changed_at` is when the
///   content last changed, `gate_checked_at` / `gate_note` record the last
///   gate check and why it created no item.
/// - `items`: an event can have several items over time (the label added
///   again, the issue reopened), at most one open (not closed, cancelled or
///   stale) and one per gate event. Each item is bound to the revision of
///   its event when the gate was satisfied (`rev_title`, `rev_body`,
///   `revision_hash`) and to the gate event itself.
/// - `item_comments`: the content hash of every trusted comment an item used.
/// - `inbound_commands`: the processing state of every operator message read
///   from WhatsApp; the read watermark moves only past final ones.
///
/// Version 16 renames `items` to `runs` and the `item_*` tables to `run_*`
/// (ADR-049 P1); the SQL of versions 1 to 15 keeps the names it was written
/// with.
const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS events (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    source          TEXT NOT NULL,
    external_id     TEXT NOT NULL,
    project         TEXT,
    kind            TEXT NOT NULL,
    title           TEXT NOT NULL,
    body            TEXT NOT NULL,
    author          TEXT,
    labels_json     TEXT NOT NULL,
    url             TEXT,
    state           TEXT NOT NULL,
    created_at      TEXT,
    updated_at      TEXT,
    raw_json        TEXT NOT NULL,
    accepted        INTEGER NOT NULL,
    first_seen_at   TEXT NOT NULL,
    last_seen_at    TEXT NOT NULL,
    changed_at      TEXT,
    gate_checked_at TEXT,
    gate_note       TEXT,
    UNIQUE (source, external_id)
);
CREATE TABLE IF NOT EXISTS items (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id           INTEGER NOT NULL REFERENCES events(id),
    repo               TEXT NOT NULL,
    title              TEXT NOT NULL,
    stage              TEXT NOT NULL,
    failed_stage       TEXT,
    error              TEXT,
    classification     TEXT,
    eval_json          TEXT,
    plan_draft         TEXT,
    plan_version       INTEGER NOT NULL DEFAULT 0,
    approved_plan      TEXT,
    approved_version   INTEGER,
    approved_at        TEXT,
    approved_via       TEXT,
    branch             TEXT,
    worktree           TEXT,
    base_ref           TEXT,
    impl_summary       TEXT,
    tests_status       TEXT,
    tests_output       TEXT,
    pr_url             TEXT,
    comment_draft      TEXT,
    comment_state      TEXT NOT NULL DEFAULT 'none',
    comment_url        TEXT,
    comment_op         TEXT,
    surface            TEXT NOT NULL DEFAULT 'none',
    group_requested_at TEXT,
    group_jid          TEXT,
    group_closed_at    TEXT,
    current_task_id    TEXT,
    last_task_id       TEXT,
    step_errors        INTEGER NOT NULL DEFAULT 0,
    created_at         TEXT NOT NULL,
    updated_at         TEXT NOT NULL,
    closed_at          TEXT,
    head_sha           TEXT,
    base_sha           TEXT,
    pushed_sha         TEXT,
    rev_title          TEXT,
    rev_body           TEXT,
    revision_hash      TEXT,
    gate_event_id      TEXT,
    label_event_id     TEXT,
    gate_actor         TEXT,
    gate_at            TEXT,
    stale_reason       TEXT
);
CREATE INDEX IF NOT EXISTS idx_items_stage ON items(stage, id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_items_open_event ON items(event_id) WHERE stage NOT IN ('closed', 'cancelled', 'stale');
CREATE UNIQUE INDEX IF NOT EXISTS idx_items_gate ON items(event_id, gate_event_id) WHERE gate_event_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS item_tasks (
    item_id    INTEGER NOT NULL REFERENCES items(id),
    task_id    TEXT NOT NULL,
    stage      TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (item_id, task_id)
);
CREATE TABLE IF NOT EXISTS item_messages (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    item_id       INTEGER NOT NULL REFERENCES items(id),
    at            TEXT NOT NULL,
    author        TEXT NOT NULL,
    via           TEXT NOT NULL,
    body          TEXT NOT NULL,
    external_ref  TEXT UNIQUE,
    pending_agent INTEGER NOT NULL DEFAULT 0,
    read_by_task  TEXT,
    wa_state      TEXT,
    wa_outbound   INTEGER
);
CREATE INDEX IF NOT EXISTS idx_item_messages_item ON item_messages(item_id, id);
CREATE TABLE IF NOT EXISTS item_transitions (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    item_id    INTEGER NOT NULL REFERENCES items(id),
    at         TEXT NOT NULL,
    from_stage TEXT,
    to_stage   TEXT NOT NULL,
    reason     TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS item_comments (
    item_id     INTEGER NOT NULL REFERENCES items(id),
    comment_id  TEXT NOT NULL,
    author      TEXT NOT NULL,
    body_hash   TEXT NOT NULL,
    recorded_at TEXT NOT NULL,
    PRIMARY KEY (item_id, comment_id)
);
CREATE TABLE IF NOT EXISTS inbound_commands (
    msg_ref     TEXT PRIMARY KEY,
    wa_row_id   INTEGER NOT NULL,
    item_key    TEXT NOT NULL,
    state       TEXT NOT NULL,
    attempts    INTEGER NOT NULL DEFAULT 0,
    error       TEXT,
    received_at TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS collaborators (
    repo       TEXT NOT NULL,
    login      TEXT NOT NULL,
    trusted    INTEGER NOT NULL,
    checked_at TEXT NOT NULL,
    PRIMARY KEY (repo, login)
);
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
)";

/// The hidden-content hold (ADR-036, "The hidden-content hold"): what an
/// item was held for, and what the operator released.
///
/// - `hold_stage`: the stage the item was held in (a release returns there).
/// - `hold_json`: the findings ([`super::hidden::Finding`] list, JSON).
/// - `hold_hash`: [`super::hidden::fingerprint`] of what the findings were
///   computed on; a release is refused when the source no longer matches.
/// - `released_hash`: the fingerprint the operator released; a later check
///   with the same fingerprint lets the item continue.
const SCHEMA_V2: &str = "
ALTER TABLE items ADD COLUMN hold_stage TEXT;
ALTER TABLE items ADD COLUMN hold_json TEXT;
ALTER TABLE items ADD COLUMN hold_hash TEXT;
ALTER TABLE items ADD COLUMN held_at TEXT;
ALTER TABLE items ADD COLUMN released_hash TEXT;
ALTER TABLE items ADD COLUMN released_at TEXT;
ALTER TABLE items ADD COLUMN released_via TEXT";

/// The issue comment needs no approval any more (ADR-036, "Operator
/// decisions"): the `review` stage and the proposed comment are gone, and
/// the `pr` stage posts the pull request link itself. Rows that exist are
/// moved as follows:
///
/// - an item in `review` whose comment was not posted (`none`, `proposed`,
///   `approved`) goes back to `pr`, which finds its pull request and posts
///   the link. `comment_op` is kept, so a comment an earlier attempt posted
///   is found by its marker and not posted twice;
/// - an item in `review` whose comment was `posted` or `skipped` would
///   have closed at the next tick: it is closed now;
/// - a failed or blocked item that stopped in `review` resumes in `pr`;
/// - `proposed` and `approved` become `none`; `comment_draft` is dropped.
///
/// Every stage change is logged in `item_transitions`.
const SCHEMA_V3: &str = "
INSERT INTO item_transitions (item_id, at, from_stage, to_stage, reason)
    SELECT id, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 'review', 'pr',
           'migrated: the issue comment needs no approval, the pr stage posts the pull request link'
      FROM items WHERE stage = 'review' AND comment_state NOT IN ('posted', 'skipped');
INSERT INTO item_transitions (item_id, at, from_stage, to_stage, reason)
    SELECT id, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 'review', 'closed',
           'migrated: the review stage was removed, the comment was already posted or skipped'
      FROM items WHERE stage = 'review' AND comment_state IN ('posted', 'skipped');
UPDATE items SET stage = 'closed', closed_at = COALESCE(closed_at, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
    WHERE stage = 'review' AND comment_state IN ('posted', 'skipped');
UPDATE items SET stage = 'pr', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE stage = 'review';
UPDATE items SET failed_stage = 'pr' WHERE failed_stage = 'review';
UPDATE items SET comment_state = 'none' WHERE comment_state IN ('proposed', 'approved');
ALTER TABLE items DROP COLUMN comment_draft";

/// Confirmation questions the pipeline asked the operator on WhatsApp
/// (ADR-036, "Operator decisions"). A question is asked in one place
/// (`scope`: `dm`; `group:<n>` until groups were removed, see [`SCHEMA_V5`]) and only the next answer from there
/// settles it, until `expires_at`. The decision is stored with what the
/// operator saw when he was asked: the plan version or the hold
/// fingerprint it binds to.
///
/// `state`: `pending`, then `confirmed` (the answer applied it), `refused`
/// (the answer was yes but the decision was refused), `declined`,
/// `replaced` (another message came instead of an answer) or `expired`.
/// `answer_ref` is the operator message being applied as the answer: set
/// before the decision runs, and the decision's own transaction closes the
/// question, so a crash never applies one answer twice.
const SCHEMA_V4: &str = "
CREATE TABLE confirmations (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    scope        TEXT NOT NULL,
    item_id      INTEGER NOT NULL REFERENCES items(id),
    decision     TEXT NOT NULL,
    plan_version INTEGER,
    hold_hash    TEXT,
    question     TEXT NOT NULL,
    asked_by     TEXT NOT NULL,
    answer_ref   TEXT,
    state        TEXT NOT NULL,
    created_at   TEXT NOT NULL,
    expires_at   TEXT NOT NULL,
    closed_at    TEXT
);
CREATE INDEX idx_confirmations_scope ON confirmations(scope, state, id)";

/// Per-item WhatsApp groups are removed (ADR-036, "No WhatsApp
/// groups"): every item's WhatsApp surface is the operator's DM.
///
/// - an item whose thread ran in a group (`group`) or waited for one
///   (`pending`) now uses the DM;
/// - a confirmation question still open in a group scope can no longer be
///   answered there: it is closed as `replaced`;
/// - the group columns are dropped. The bot's own group tables in
///   whatsapp.db are dropped by the bot after it has left every group they
///   record (messaging/whatsapp/src/work.ts).
const SCHEMA_V5: &str = "
UPDATE items SET surface = 'dm' WHERE surface IN ('group', 'pending');
UPDATE confirmations SET state = 'replaced', closed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
    WHERE scope LIKE 'group:%' AND state = 'pending';
ALTER TABLE items DROP COLUMN group_requested_at;
ALTER TABLE items DROP COLUMN group_jid;
ALTER TABLE items DROP COLUMN group_closed_at";

/// WhatsApp gets short notices, not thread messages (ADR-036, "WhatsApp gets short
/// notices"). `item_messages.notice` is the code-owned notice a thread
/// message sends to the operator's DM (NULL: nothing is sent). Thread
/// messages still waiting to be copied to WhatsApp in full are not sent any
/// more: the long bodies stay on the dashboard.
const SCHEMA_V6: &str = "
ALTER TABLE item_messages ADD COLUMN notice TEXT;
UPDATE item_messages SET wa_state = 'none' WHERE wa_state IS NULL";

/// Plans are passed whole or refused, and every accepted plan version is
/// kept (ADR-036, "Plans are never cut"):
///
/// - `plan_versions`: one row per accepted plan version of an item, its
///   text whole and when the agent proposed it;
/// - `item_messages.plan_version`: the plan version an agent reply carried
///   (the brief's history shows a reference in its place);
/// - `items.plan_refused_chars`, `items.plan_refusals`: the length of the
///   latest proposed plan when it was refused for its length (NULL when the
///   latest reply was accepted), and how many replies in a row were.
///
/// Backfill, where known: the plan each existing agent reply carried (its
/// `── plan vN ──` block), then the item's `plan_draft` (the latest plan)
/// and `approved_plan`, which are the authoritative text of their versions.
/// A Rust step: it parses the shown replies. It is one transaction and
/// every statement is repeatable, so a crash before the version row is
/// recorded runs it again safely.
fn schema_v7(pool: &SqlitePool) -> futures::future::BoxFuture<'_, Result<()>> {
    Box::pin(async move {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS plan_versions (
                item_id     INTEGER NOT NULL REFERENCES items(id),
                version     INTEGER NOT NULL,
                text        TEXT NOT NULL,
                proposed_at TEXT NOT NULL,
                PRIMARY KEY (item_id, version)
            )",
        )
        .execute(&mut *tx)
        .await?;
        for (table, col, ddl) in [
            ("item_messages", "plan_version", "ALTER TABLE item_messages ADD COLUMN plan_version INTEGER"),
            ("items", "plan_refused_chars", "ALTER TABLE items ADD COLUMN plan_refused_chars INTEGER"),
            ("items", "plan_refusals", "ALTER TABLE items ADD COLUMN plan_refusals INTEGER NOT NULL DEFAULT 0"),
        ] {
            let have: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = ?1"))
                .bind(col)
                .fetch_one(&mut *tx)
                .await?;
            if have == 0 {
                sqlx::query(ddl).execute(&mut *tx).await?;
            }
        }
        // The plan each agent reply carried.
        let replies: Vec<(i64, i64, String, String)> =
            sqlx::query_as("SELECT id, item_id, at, body FROM item_messages WHERE author = 'agent' AND plan_version IS NULL")
                .fetch_all(&mut *tx)
                .await?;
        for (id, item_id, at, body) in replies {
            let Some(v) = carried_plan_version(&body) else { continue };
            sqlx::query("UPDATE item_messages SET plan_version = ?2 WHERE id = ?1").bind(id).bind(v).execute(&mut *tx).await?;
            if let Some(text) = super::planning::shown_plan(&body, &super::planning::plan_label(v)).filter(|t| !t.is_empty()) {
                sqlx::query("INSERT OR IGNORE INTO plan_versions (item_id, version, text, proposed_at) VALUES (?1, ?2, ?3, ?4)")
                    .bind(item_id)
                    .bind(v)
                    .bind(text)
                    .bind(&at)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        // The item's own record of its approved and its latest plan. When
        // no reply dates a version, the approval (the plan was proposed
        // before it) or the item's last change stands in.
        for (text_col, version_col, at_fallback) in
            [("approved_plan", "approved_version", "COALESCE(i.approved_at, i.updated_at)"), ("plan_draft", "plan_version", "i.updated_at")]
        {
            sqlx::query(&format!(
                "INSERT INTO plan_versions (item_id, version, text, proposed_at)
                 SELECT i.id, i.{version_col}, i.{text_col},
                        COALESCE((SELECT MAX(m.at) FROM item_messages m
                                   WHERE m.item_id = i.id AND m.author = 'agent' AND m.plan_version = i.{version_col}),
                                 {at_fallback})
                   FROM items i
                  WHERE i.{text_col} IS NOT NULL AND i.{version_col} IS NOT NULL AND i.{version_col} > 0
                 ON CONFLICT (item_id, version) DO UPDATE SET text = excluded.text"
            ))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    })
}

/// The plan version a shown agent reply carries: the version of its last
/// `── plan vN ──` line that has a matching end line after it.
fn carried_plan_version(body: &str) -> Option<i64> {
    let mut found = None;
    for (i, _) in body.match_indices("── plan v") {
        let rest = &body[i + "── plan v".len()..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        let Ok(v) = digits.parse::<i64>() else { continue };
        if rest[digits.len()..].starts_with(" ──") && super::planning::shown_plan(body, &super::planning::plan_label(v)).is_some() {
            found = Some(v);
        }
    }
    found
}

/// The database's name before the ADR-036 rename (the feature was called
/// intake).
pub const LEGACY_DB_PATH: &str = "memory/intake.db";

/// Rename the legacy database to work.db once, under an exclusive lock on
/// `memory/work-db-rename.lock`. The `-wal` and `-shm` files move first and
/// the main file last, so an interrupted rename is finished by the next
/// call. The current Intake service uses the same original path, so
/// ownership is checked against the old Work schema before moving it.
pub fn adopt_legacy_db(workspace_root: &Path) -> Result<()> {
    let old = workspace_root.join(LEGACY_DB_PATH);
    let new = workspace_root.join(super::WORK_DB_PATH);
    if !old.exists() || new.exists() {
        return Ok(());
    }
    let lock_path = workspace_root.join("memory/work-db-rename.lock");
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path)?;
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).map_err(|e| anyhow::anyhow!("locking {}: {e}", lock_path.display()))?;
    // Checked again under the lock: another process may have renamed it.
    if !old.exists() || new.exists() {
        return Ok(());
    }
    let new_wal = workspace_root.join("memory/work.db-wal");
    let old_wal = workspace_root.join("memory/intake.db-wal");
    let interrupted = new_wal.exists() && !old_wal.exists();
    if !interrupted {
        let db = rusqlite::Connection::open_with_flags(&old, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .context("opening intake.db to check for legacy work data")?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        let legacy: bool = db.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'meta')",
            [],
            |row| row.get(0),
        )?;
        if !legacy {
            return Ok(());
        }
    }
    for suffix in ["-wal", "-shm"] {
        let from = PathBuf::from(format!("{}{suffix}", old.display()));
        match std::fs::rename(&from, format!("{}{suffix}", new.display())) {
            Ok(()) => {}
            // No such file: nothing to move (a closed database removes it).
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(anyhow::Error::new(e).context(format!("renaming {}", from.display()))),
        }
    }
    std::fs::rename(&old, &new).with_context(|| format!("renaming {} to {}", old.display(), new.display()))?;
    tracing::info!("work: renamed {LEGACY_DB_PATH} to {}", super::WORK_DB_PATH);
    Ok(())
}

/// Versioned migrations (ADR-020).
pub const MIGRATIONS: &[crate::migrate::Migration] = &[
    crate::migrate::Migration { version: 1, name: "work schema", step: crate::migrate::Step::Sql(SCHEMA_V1) },
    crate::migrate::Migration { version: 2, name: "hidden-content hold", step: crate::migrate::Step::Sql(SCHEMA_V2) },
    crate::migrate::Migration { version: 3, name: "no comment approval", step: crate::migrate::Step::Sql(SCHEMA_V3) },
    crate::migrate::Migration { version: 4, name: "operator confirmations", step: crate::migrate::Step::Sql(SCHEMA_V4) },
    crate::migrate::Migration { version: 5, name: "no whatsapp groups", step: crate::migrate::Step::Sql(SCHEMA_V5) },
    crate::migrate::Migration { version: 6, name: "whatsapp notices", step: crate::migrate::Step::Sql(SCHEMA_V6) },
    crate::migrate::Migration { version: 7, name: "plan versions", step: crate::migrate::Step::Rust(schema_v7) },
    crate::migrate::Migration { version: 8, name: "work rename", step: crate::migrate::Step::Sql(SCHEMA_V8) },
    crate::migrate::Migration { version: 9, name: "review stages", step: crate::migrate::Step::Sql(SCHEMA_V9) },
    crate::migrate::Migration { version: 10, name: "note details", step: crate::migrate::Step::Sql(SCHEMA_V10) },
    crate::migrate::Migration { version: 11, name: "last viewed", step: crate::migrate::Step::Sql(SCHEMA_V11) },
    crate::migrate::Migration { version: 12, name: "deferred notices", step: crate::migrate::Step::Sql(SCHEMA_V12) },
    crate::migrate::Migration { version: 13, name: "approval confirmations", step: crate::migrate::Step::Sql(SCHEMA_V13) },
    crate::migrate::Migration { version: 14, name: "action times", step: crate::migrate::Step::Sql(SCHEMA_V14) },
    crate::migrate::Migration { version: 15, name: "confirmation epoch", step: crate::migrate::Step::Sql(SCHEMA_V15) },
    crate::migrate::Migration { version: 16, name: "items become runs", step: crate::migrate::Step::Sql(SCHEMA_V16) },
    crate::migrate::Migration { version: 17, name: "run data model", step: crate::migrate::Step::Rust(items::schema_v17) },
    crate::migrate::Migration { version: 18, name: "run state machine", step: crate::migrate::Step::Sql(SCHEMA_V18) },
    crate::migrate::Migration { version: 19, name: "item cleanup", step: crate::migrate::Step::Sql(SCHEMA_V19) },
    crate::migrate::Migration { version: 20, name: "gates", step: crate::migrate::Step::Sql(SCHEMA_V20) },
    crate::migrate::Migration { version: 21, name: "join intents and run clean-up", step: crate::migrate::Step::Sql(SCHEMA_V21) },
    crate::migrate::Migration { version: 22, name: "result modes", step: crate::migrate::Step::Sql(SCHEMA_V22) },
    crate::migrate::Migration { version: 23, name: "sandboxed commands and builder runners", step: crate::migrate::Step::Sql(SCHEMA_V23) },
    crate::migrate::Migration { version: 24, name: "push intent target", step: crate::migrate::Step::Sql(SCHEMA_V24) },
    crate::migrate::Migration { version: 25, name: "issue runs on the run states", step: crate::migrate::Step::Rust(v25::schema_v25) },
    crate::migrate::Migration { version: 26, name: "publication lookups and the sandbox proof version", step: crate::migrate::Step::Sql(SCHEMA_V26) },
    crate::migrate::Migration { version: 27, name: "the model table's choices", step: crate::migrate::Step::Sql(SCHEMA_V27) },
    crate::migrate::Migration { version: 28, name: "choice outcomes, waits and unlisted models", step: crate::migrate::Step::Sql(SCHEMA_V28) },
    crate::migrate::Migration { version: 29, name: "confirmations of intake arrivals", step: crate::migrate::Step::Sql(SCHEMA_V29) },
    crate::migrate::Migration {
        version: 30,
        name: "remove tool approval confirmations",
        step: crate::migrate::Step::Sql(
            "DELETE FROM confirmations WHERE approval_id IS NOT NULL;
             ALTER TABLE confirmations DROP COLUMN approval_id;",
        ),
    },
];

/// This database and its migrations (ADR-043).
pub const SCHEMA: crate::migrate::Schema = crate::migrate::Schema { db: super::WORK_DB_PATH, migrations: MIGRATIONS };

/// Open (creating and migrating) work.db. Writers only.
pub async fn open(workspace_root: &Path) -> Result<SqlitePool> {
    adopt_legacy_db(workspace_root)?;
    let pool = crate::db::open(&workspace_root.join(super::WORK_DB_PATH)).await?;
    crate::migrate::migrate(&pool, &SCHEMA)
    .await
    .context("migrating work.db")?;
    Ok(pool)
}

/// The feature was renamed from intake to work (ADR-036): stored keys that
/// carry the old prefix (the last poll time per repo,
/// `lastpoll:intake:github:<repo>`) take the new one. The poll cursors
/// themselves live in chore_state.db, which migrates them the same way.
const SCHEMA_V8: &str = "
UPDATE OR IGNORE meta SET key = 'work:' || substr(key, 8) WHERE key LIKE 'intake:%';
UPDATE OR IGNORE meta SET key = 'lastpoll:work:' || substr(key, 17) WHERE key LIKE 'lastpoll:intake:%'";

/// The stages after the draft pull request (ADR-036, "Work items after the
/// draft PR"): `in_review` (the draft PR is open), then `merged` or
/// `not_merged` (terminal). An item with a PR used to go to `closed`
/// straight away.
///
/// - The unique index of open items per event is rebuilt with the new
///   terminal stages, so a merged item does not count as open.
/// - A `closed` item with a `pr_url` goes to `in_review` (logged): the
///   migration cannot read GitHub, so the first poll settles it as merged,
///   not merged, or still in review. Only the newest such item of an event
///   moves, and only when the event has no other open item, so the index
///   holds.
const SCHEMA_V9: &str = "
DROP INDEX IF EXISTS idx_items_open_event;
CREATE TEMP TABLE v9_to_review AS
    SELECT i.id FROM items i
     WHERE i.stage = 'closed' AND i.pr_url IS NOT NULL
       AND i.id = (SELECT MAX(x.id) FROM items x WHERE x.event_id = i.event_id AND x.stage = 'closed' AND x.pr_url IS NOT NULL)
       AND NOT EXISTS (SELECT 1 FROM items o WHERE o.event_id = i.event_id AND o.id <> i.id
                          AND o.stage NOT IN ('closed','cancelled','stale'));
INSERT INTO item_transitions (item_id, at, from_stage, to_stage, reason)
    SELECT id, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 'closed', 'in_review',
           'migrated: an item with a draft PR waits for its review, and the next poll reads the PR state'
      FROM v9_to_review;
UPDATE items SET stage = 'in_review', closed_at = NULL, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
    WHERE id IN (SELECT id FROM v9_to_review);
DROP TABLE v9_to_review;
CREATE UNIQUE INDEX idx_items_open_event ON items(event_id) WHERE stage NOT IN ('closed','cancelled','stale','merged','not_merged')";

/// A Nucleus note is one short line (`body`) and its longer part
/// (`details`, shown collapsed on the dashboard). Older notes keep their
/// whole text in `body`; the dashboard shows their first line and
/// collapses the rest.
const SCHEMA_V10: &str = "ALTER TABLE item_messages ADD COLUMN details TEXT";

/// When the operator last had the item's page open on the dashboard (the
/// page records it while it polls). No WhatsApp notice goes out for an
/// item viewed within the last two minutes.
const SCHEMA_V11: &str = "ALTER TABLE items ADD COLUMN last_viewed_at TEXT";

/// Why a notice waits instead of going to WhatsApp. `viewed:<stage>:<plan
/// version>`: the item's page was open; the notice goes out once it has
/// not been viewed for two minutes, unless the item moved on from that
/// stage or plan, or the operator wrote after it (then `obsolete`, and
/// nothing is sent).
const SCHEMA_V12: &str = "ALTER TABLE item_messages ADD COLUMN wa_hold TEXT";

/// Approval answers on WhatsApp (ADR-040 §4) use the same confirmation
/// questions as item decisions: a question about an approval request has no
/// item (`item_id` NULL) and binds to the request number and the action
/// hash the operator was shown. SQLite cannot drop a NOT NULL constraint,
/// so the table is rebuilt with its rows.
const SCHEMA_V13: &str = "
CREATE TABLE confirmations_v13 (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    scope        TEXT NOT NULL,
    item_id      INTEGER REFERENCES items(id),
    decision     TEXT NOT NULL,
    plan_version INTEGER,
    hold_hash    TEXT,
    question     TEXT NOT NULL,
    asked_by     TEXT NOT NULL,
    answer_ref   TEXT,
    state        TEXT NOT NULL,
    created_at   TEXT NOT NULL,
    expires_at   TEXT NOT NULL,
    closed_at    TEXT,
    approval_id  INTEGER,
    action_hash  TEXT
);
INSERT INTO confirmations_v13 (id, scope, item_id, decision, plan_version, hold_hash, question, asked_by, answer_ref, state,
                               created_at, expires_at, closed_at)
    SELECT id, scope, item_id, decision, plan_version, hold_hash, question, asked_by, answer_ref, state,
           created_at, expires_at, closed_at FROM confirmations;
DROP TABLE confirmations;
ALTER TABLE confirmations_v13 RENAME TO confirmations;
CREATE INDEX idx_confirmations_scope ON confirmations(scope, state, id)";

/// When the pipeline pushed an item's branch, opened its draft pull request
/// and posted its issue comment (ADR-044): the action list and the check of
/// statements in replies read these.
const SCHEMA_V14: &str = "
ALTER TABLE items ADD COLUMN pushed_at TEXT;
ALTER TABLE items ADD COLUMN pr_opened_at TEXT;
ALTER TABLE items ADD COLUMN comment_posted_at TEXT";

/// The authorization epoch a confirmation was asked in (ADR-043 §4). A
/// confirmation counts as open only in the epoch it was asked in
/// ([`open_confirmation`], [`claim_confirmation`]), so a question that a
/// snapshot restore brings back is refused even when the restore stopped
/// before it closed the open questions. Rows that exist when this runs get
/// epoch 0: in a later epoch they are refused, and the operator is asked
/// again.
const SCHEMA_V15: &str = "ALTER TABLE confirmations ADD COLUMN epoch INTEGER NOT NULL DEFAULT 0";

/// Work items become runs (ADR-049 §1.1, package P1): one name per thing,
/// so that "item" can name one part of a run later. Only names change:
///
/// - the tables `items`, `item_messages`, `item_transitions`,
///   `item_comments` and `item_tasks` become `runs`, `run_messages`,
///   `run_transitions`, `run_comments` and `run_tasks`;
/// - the column `item_id` becomes `run_id` in the four child tables, in
///   `plan_versions` and in `confirmations`;
/// - the indexes on these tables take the new names (dropped and created
///   again with the same columns and conditions).
///
/// Every row and every id is kept: `#n` of an item is `#n` of its run.
/// SQLite rewrites the foreign keys and the index columns that name a
/// renamed table or column. `inbound_commands.item_key` keeps its name, as
/// the WhatsApp bot's `work_inbound.item_key` does: the bot is not part of
/// this rename.
const SCHEMA_V16: &str = "
ALTER TABLE items RENAME TO runs;
ALTER TABLE item_messages RENAME TO run_messages;
ALTER TABLE item_transitions RENAME TO run_transitions;
ALTER TABLE item_comments RENAME TO run_comments;
ALTER TABLE item_tasks RENAME TO run_tasks;
ALTER TABLE run_messages RENAME COLUMN item_id TO run_id;
ALTER TABLE run_transitions RENAME COLUMN item_id TO run_id;
ALTER TABLE run_comments RENAME COLUMN item_id TO run_id;
ALTER TABLE run_tasks RENAME COLUMN item_id TO run_id;
ALTER TABLE plan_versions RENAME COLUMN item_id TO run_id;
ALTER TABLE confirmations RENAME COLUMN item_id TO run_id;
DROP INDEX idx_items_stage;
DROP INDEX idx_items_open_event;
DROP INDEX idx_items_gate;
DROP INDEX idx_item_messages_item;
CREATE INDEX idx_runs_stage ON runs(stage, id);
CREATE UNIQUE INDEX idx_runs_open_event ON runs(event_id) WHERE stage NOT IN ('closed','cancelled','stale','merged','not_merged');
CREATE UNIQUE INDEX idx_runs_gate ON runs(event_id, gate_event_id) WHERE gate_event_id IS NOT NULL;
CREATE INDEX idx_run_messages_run ON run_messages(run_id, id)";

/// Which state machine drove a run (ADR-049 P3): `issue_stages` for the
/// issue pipeline's runs, `run_states` for the runs `nucleus work start`
/// created. Migration 25 (package P11) moves every run to the run states
/// and drops the column.
const SCHEMA_V18: &str = "ALTER TABLE runs ADD COLUMN machine TEXT NOT NULL DEFAULT 'issue_stages'";

/// The schema version this code writes.
/// The time a finished run's item was reconciled (review P5-04): its tasks
/// stopped, its clone and refs removed. Items of the old stages have nothing
/// to reconcile and are marked at once.
const SCHEMA_V19: &str = "ALTER TABLE items ADD COLUMN cleaned_at TEXT;
UPDATE items SET cleaned_at = strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE run_id IN (SELECT id FROM runs WHERE machine = 'issue_stages');";

/// The secrets gate's result bound to the commit it scanned, and the count
/// of reviewer outputs refused in a row (ADR-049 P9).
const SCHEMA_V20: &str = "ALTER TABLE runs ADD COLUMN secrets_sha TEXT;
ALTER TABLE runs ADD COLUMN secrets_status TEXT;
ALTER TABLE runs ADD COLUMN review_refusals INTEGER NOT NULL DEFAULT 0;";

/// The join intent (review P7-02): the exact commit a join is about to put
/// under the integration ref, written before the ref moves and finished or
/// abandoned with the item's state change. The run-level clean-up state of a
/// finished run (review P7-03) replaces the per-item marker of migration 19:
/// NULL while it runs, `done`, or `incomplete` after its bound.
const SCHEMA_V21: &str = "CREATE TABLE join_intents (
    run_id     INTEGER PRIMARY KEY REFERENCES runs(id),
    item_id    INTEGER NOT NULL REFERENCES items(id),
    old_sha    TEXT NOT NULL,
    new_sha    TEXT NOT NULL,
    tree       TEXT NOT NULL,
    created_at TEXT NOT NULL
);
ALTER TABLE runs ADD COLUMN cleanup_state TEXT;
ALTER TABLE runs ADD COLUMN cleanup_passes INTEGER NOT NULL DEFAULT 0;
UPDATE runs SET cleanup_state = 'done' WHERE machine = 'issue_stages';
ALTER TABLE items DROP COLUMN cleaned_at;";

/// Publishing (ADR-049 P10): the commit a push is about to send
/// (`push_intent`, written before the push, so the next tick recognizes
/// its own push by that recorded id), the count of rejoins onto a moved
/// default branch, and the rejoin intent (the integration commit a rejoin
/// is about to put under the integration ref).
const SCHEMA_V22: &str = "ALTER TABLE runs ADD COLUMN push_intent TEXT;
ALTER TABLE runs ADD COLUMN rejoins INTEGER NOT NULL DEFAULT 0;
CREATE TABLE rejoin_intents (
    run_id          INTEGER PRIMARY KEY REFERENCES runs(id),
    old_integration TEXT NOT NULL,
    new_integration TEXT NOT NULL,
    new_base        TEXT NOT NULL,
    joins_json      TEXT NOT NULL,
    created_at      TEXT NOT NULL
);";

/// Review P9 fixes: whether each build check and the run's test run were
/// recorded as having run sandboxed (set only by the code path that started
/// the sandbox and saw it apply; a merge by code requires them), and the
/// runner each builder's session started with (copied from tasks.db when
/// the item is collected; an independent review must come from another).
const SCHEMA_V23: &str = "ALTER TABLE items ADD COLUMN build_sandboxed INTEGER NOT NULL DEFAULT 0;
ALTER TABLE items ADD COLUMN builder_runner TEXT;
ALTER TABLE runs ADD COLUMN tests_sandboxed INTEGER NOT NULL DEFAULT 0;";

/// Review P10-07: the push intent's target (the remote URL and the full
/// ref name), stored with its commit, so its meaning does not depend on the
/// settings or the applied mode after a restart.
const SCHEMA_V24: &str = "ALTER TABLE runs ADD COLUMN push_target TEXT;";

/// Migration 29 (ADR-049 C12): a confirmation may be about an intake
/// arrival (the operator's voice note or forwarded message, asked before it
/// starts work).
const SCHEMA_V29: &str = "ALTER TABLE confirmations ADD COLUMN arrival_id INTEGER;";

/// Migration 28 (ADR-049 C2 fix round):
/// - `level_choices.outcome`: how the chosen session ended (`unavailable`:
///   its model could not start or another model answered, review C2-01;
///   `on_node`: a node could not start it, C2-04; `ended`; `done`), and
///   `answered_model`: the model that answered (C2-09);
/// - `choice_waits`: sessions whose level has no entry left that can start
///   (C2-01), one row per run, role and item, for the needs-you line;
/// - `unlisted_models`: models that answered for an entry without `model`
///   and are not in the provider's `allowed` list (C2-05), once per id.
const SCHEMA_V28: &str = "ALTER TABLE level_choices ADD COLUMN outcome TEXT;
ALTER TABLE level_choices ADD COLUMN answered_model TEXT;
CREATE INDEX idx_level_choices_task ON level_choices(task_id);
CREATE TABLE choice_waits (
    key      TEXT PRIMARY KEY,
    run_id   INTEGER NOT NULL REFERENCES runs(id),
    item_id  INTEGER,
    role     TEXT NOT NULL CHECK (role IN ('lead', 'builder', 'reviewer')),
    level    TEXT NOT NULL CHECK (level IN ('lead', 'hard', 'simple')),
    since    TEXT NOT NULL
);
CREATE TABLE unlisted_models (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    model    TEXT NOT NULL UNIQUE,
    provider TEXT NOT NULL,
    task_id  TEXT NOT NULL,
    seen_at  TEXT NOT NULL
);";

/// Migration 27 (ADR-049 C2, the model table):
/// - `items.builder_model`, `run_reviews.model`: the model the builder's or
///   reviewer's session started with, copied from its task as the runner is;
/// - `runs.lead_runner`, `runs.lead_model`: the latest lead turn's choice;
/// - `level_choices`: every choice made at dispatch (run, item, task, role,
///   level, provider, runner, model, position in the level's entries, why),
///   for the per-model record and the fallback rule (C6).
const SCHEMA_V27: &str = "ALTER TABLE items ADD COLUMN builder_model TEXT;
ALTER TABLE run_reviews ADD COLUMN model TEXT;
ALTER TABLE runs ADD COLUMN lead_runner TEXT;
ALTER TABLE runs ADD COLUMN lead_model TEXT;
CREATE TABLE level_choices (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id     INTEGER NOT NULL REFERENCES runs(id),
    item_id    INTEGER REFERENCES items(id),
    task_id    TEXT NOT NULL,
    role       TEXT NOT NULL CHECK (role IN ('lead', 'builder', 'reviewer')),
    level      TEXT NOT NULL CHECK (level IN ('lead', 'hard', 'simple')),
    provider   TEXT,
    runner     TEXT NOT NULL,
    model      TEXT NOT NULL,
    position   INTEGER NOT NULL,
    why        TEXT NOT NULL,
    chosen_at  TEXT NOT NULL
);
CREATE INDEX idx_level_choices_run ON level_choices(run_id, id);";

/// Migration 26 (ADR-049 P11 fix round):
/// - `runs.publication_lookup` (review P11-02): the old pull-request branch
///   (`nucleus/item-<n>`) of a run that may have opened a pull request
///   before migration 25 moved it on without one. The migration cannot
///   read the remote; the first tick looks the pull request up
///   (`pipeline::run_states::look_up_publication`). Set for every run
///   that is not finished or in review, has no recorded pull request and
///   records an old item branch.
/// - `runs.tests_sandbox_rule`, `items.build_sandbox_rule` (review P11-03):
///   the version of the sandbox proof that recorded a "ran sandboxed"
///   fact ([`crate::work::gates::SANDBOX_PROOF_VERSION`]). Every stored
///   fact is reset to false: earlier builds wrote true on macOS.
/// - An item migration 25 marked built without a build check (an old `pr`
///   run's item, review P11-09) goes back to collected, so its build check
///   runs before the join.
const SCHEMA_V26: &str = "ALTER TABLE runs ADD COLUMN publication_lookup TEXT;
ALTER TABLE runs ADD COLUMN tests_sandbox_rule INTEGER;
ALTER TABLE items ADD COLUMN build_sandbox_rule INTEGER;
UPDATE runs SET tests_sandboxed = 0;
UPDATE items SET build_sandboxed = 0;
UPDATE runs SET publication_lookup = branch
 WHERE branch LIKE 'nucleus/item-%' AND pr_url IS NULL
   AND stage NOT IN ('in_review', 'not_merged', 'merged', 'finished', 'closed', 'cancelled', 'stale');
INSERT INTO item_transitions (item_id, at, from_state, to_state, who, reason)
 SELECT i.id, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 'built', 'collected', 'code',
        'migration 26: built before migration 25 without a build check, which runs now'
   FROM items i JOIN runs r ON r.id = i.run_id
  WHERE i.state = 'built' AND i.build_status IS NULL AND i.head_sha IS NOT NULL
    AND r.stage NOT IN ('in_review', 'not_merged', 'merged', 'finished', 'closed', 'cancelled', 'stale');
UPDATE items SET state = 'collected', current_task_id = NULL
 WHERE state = 'built' AND build_status IS NULL AND head_sha IS NOT NULL
   AND run_id IN (SELECT id FROM runs WHERE stage NOT IN ('in_review', 'not_merged', 'merged', 'finished', 'closed', 'cancelled', 'stale'));";

/// The highest migration of work.db (review P11F-02): a reader (the
/// dashboard) treats a database below it as not ready.
/// `schema_version_is_the_highest_migration` keeps it equal to the ledger.
pub const SCHEMA_VERSION: i64 = 29;

/// True when `pool` (a read-only work.db) has the full schema: the
/// migration ledger records [`SCHEMA_VERSION`] and the run tables exist.
/// An empty file, or a database a writer is still creating, is not ready.
pub async fn schema_ready(pool: &SqlitePool) -> bool {
    let tables: i64 = match sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('schema_migrations', 'events', 'runs', 'run_messages', 'run_transitions', 'run_tasks', 'items')",
    )
    .fetch_one(pool)
    .await
    {
        Ok(n) => n,
        Err(_) => return false,
    };
    if tables != 7 {
        return false;
    }
    matches!(
        sqlx::query_scalar::<_, Option<i64>>("SELECT MAX(version) FROM schema_migrations").fetch_one(pool).await,
        Ok(Some(v)) if v >= SCHEMA_VERSION
    )
}

/// Open an existing work.db read-only (dashboard reads).
pub async fn open_read_only(workspace_root: &Path) -> Result<SqlitePool> {
    adopt_legacy_db(workspace_root)?;
    crate::db::open_read_only(&workspace_root.join(super::WORK_DB_PATH)).await
}

// ── events ───────────────────────────────────────────────────────────────

const EVENT_COLUMNS: &str = "id, source, external_id, project, kind, title, body, author, labels_json, url, \
    state, created_at, updated_at, accepted, first_seen_at, last_seen_at, gate_note";

fn event_from_row(r: &sqlx::sqlite::SqliteRow) -> Result<Event> {
    Ok(Event {
        id: r.try_get("id")?,
        source: r.try_get("source")?,
        external_id: r.try_get("external_id")?,
        project: r.try_get("project")?,
        kind: r.try_get("kind")?,
        title: r.try_get("title")?,
        body: r.try_get("body")?,
        author: r.try_get("author")?,
        labels: serde_json::from_str(&r.try_get::<String, _>("labels_json")?).unwrap_or_default(),
        url: r.try_get("url")?,
        state: r.try_get("state")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
        accepted: r.try_get::<i64, _>("accepted")? != 0,
        first_seen_at: r.try_get("first_seen_at")?,
        last_seen_at: r.try_get("last_seen_at")?,
        gate_note: r.try_get("gate_note")?,
    })
}

/// What [`upsert_event`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upsert {
    Inserted,
    /// The record existed and a field changed.
    Updated,
    /// The record existed unchanged (the source reported it again).
    Unchanged,
}

fn validate_event(e: &NewEvent) -> Result<()> {
    if e.source.trim().is_empty() || e.external_id.trim().is_empty() {
        bail!("an event needs a source and an external id");
    }
    if !e.source.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("the source name {:?} may contain only letters, digits, - and _", e.source);
    }
    if e.title.trim().is_empty() {
        bail!("an event needs a title");
    }
    if !matches!(e.state.as_str(), "open" | "closed") {
        bail!("the event state must be open or closed, not {:?}", e.state);
    }
    Ok(())
}

/// Record an event, deduplicated by `(source, external_id)`: the first
/// report inserts it, a later report updates the fields the source may
/// change (title, body, labels, state, gate decision, raw). One transaction.
/// Also returns the event as it was before, for an update.
pub async fn upsert_event(pool: &SqlitePool, e: &NewEvent) -> Result<(Event, Upsert, Option<Event>)> {
    validate_event(e)?;
    let now = crate::timestamp::now();
    let labels = serde_json::to_string(&e.labels)?;
    let raw = serde_json::to_string(&e.raw)?;
    let norm = |t: &Option<String>| t.as_deref().map(crate::timestamp::to_sortable);
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let existing = sqlx::query(&format!(
        "SELECT {EVENT_COLUMNS}, raw_json FROM events WHERE source = ?1 AND external_id = ?2"
    ))
    .bind(&e.source)
    .bind(&e.external_id)
    .fetch_optional(&mut *tx)
    .await?;
    let kind = match existing {
        None => {
            sqlx::query(
                "INSERT INTO events (source, external_id, project, kind, title, body, author, labels_json,
                                     url, state, created_at, updated_at, raw_json, accepted,
                                     first_seen_at, last_seen_at, changed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15, ?15)",
            )
            .bind(&e.source)
            .bind(&e.external_id)
            .bind(&e.project)
            .bind(&e.kind)
            .bind(&e.title)
            .bind(&e.body)
            .bind(&e.author)
            .bind(&labels)
            .bind(&e.url)
            .bind(&e.state)
            .bind(norm(&e.created_at))
            .bind(norm(&e.updated_at))
            .bind(&raw)
            .bind(e.accepted as i64)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
            (Upsert::Inserted, None)
        }
        Some(row) => {
            let old = event_from_row(&row)?;
            let old_raw: String = row.try_get("raw_json")?;
            let changed = old.title != e.title
                || old.body != e.body
                || old.labels != e.labels
                || old.state != e.state
                || old.accepted != e.accepted
                || old.url != e.url
                || old.project != e.project
                || old_raw != raw;
            sqlx::query(
                "UPDATE events SET project = ?3, kind = ?4, title = ?5, body = ?6, author = ?7,
                        labels_json = ?8, url = ?9, state = ?10, updated_at = COALESCE(?11, updated_at),
                        raw_json = ?12, accepted = ?13, last_seen_at = ?14,
                        changed_at = CASE WHEN ?15 THEN ?14 ELSE changed_at END
                  WHERE source = ?1 AND external_id = ?2",
            )
            .bind(&e.source)
            .bind(&e.external_id)
            .bind(&e.project)
            .bind(&e.kind)
            .bind(&e.title)
            .bind(&e.body)
            .bind(&e.author)
            .bind(&labels)
            .bind(&e.url)
            .bind(&e.state)
            .bind(norm(&e.updated_at))
            .bind(&raw)
            .bind(e.accepted as i64)
            .bind(&now)
            .bind(changed)
            .execute(&mut *tx)
            .await?;
            (if changed { Upsert::Updated } else { Upsert::Unchanged }, Some(old))
        }
    };
    tx.commit().await?;
    let ev = event_by_key(pool, &e.source, &e.external_id).await?.context("event vanished")?;
    Ok((ev, kind.0, kind.1))
}

pub async fn event_by_key(pool: &SqlitePool, source: &str, external_id: &str) -> Result<Option<Event>> {
    let row = sqlx::query(&format!("SELECT {EVENT_COLUMNS} FROM events WHERE source = ?1 AND external_id = ?2"))
        .bind(source)
        .bind(external_id)
        .fetch_optional(pool)
        .await?;
    row.map(|r| event_from_row(&r)).transpose()
}

/// The event `(source, external_id)`, when it exists.
pub async fn event_by_ref(pool: &SqlitePool, source: &str, external_id: &str) -> Result<Option<Event>> {
    let row = sqlx::query(&format!("SELECT {EVENT_COLUMNS} FROM events WHERE source = ?1 AND external_id = ?2"))
        .bind(source)
        .bind(external_id)
        .fetch_optional(pool)
        .await?;
    row.as_ref().map(event_from_row).transpose()
}

pub async fn event(pool: &SqlitePool, id: i64) -> Result<Event> {
    let row = sqlx::query(&format!("SELECT {EVENT_COLUMNS} FROM events WHERE id = ?1"))
        .bind(id)
        .fetch_one(pool)
        .await
        .with_context(|| format!("no event {id}"))?;
    event_from_row(&row)
}

/// Accepted, open events of `source` on one of `projects` that have no
/// open run and changed since their gate was last checked: the candidates
/// for a new run.
pub async fn gate_candidates(pool: &SqlitePool, source: &str, projects: &[String]) -> Result<Vec<Event>> {
    let rows = sqlx::query(&format!(
        "SELECT {EVENT_COLUMNS} FROM events e
          WHERE source = ?1 AND accepted = 1 AND state = 'open'
            AND (gate_checked_at IS NULL OR gate_checked_at < COALESCE(changed_at, last_seen_at))
            AND NOT EXISTS (SELECT 1 FROM runs i WHERE i.event_id = e.id AND i.stage NOT IN {terminal})
          ORDER BY id",
        terminal = RunState::terminal_sql()
    ))
    .bind(source)
    .fetch_all(pool)
    .await?;
    let lower: Vec<String> = projects.iter().map(|p| p.to_lowercase()).collect();
    let mut out = Vec::new();
    for r in &rows {
        let e = event_from_row(r)?;
        if e.project.as_deref().map(|p| lower.contains(&p.to_lowercase())).unwrap_or(false) {
            out.push(e);
        }
    }
    Ok(out)
}

/// Set the stored title and body of event `id` to what the source returned
/// live (the gate check binds a run to that text; a later poll compares).
pub async fn set_event_content(pool: &SqlitePool, id: i64, title: &str, body: &str) -> Result<()> {
    sqlx::query("UPDATE events SET title = ?2, body = ?3 WHERE id = ?1")
        .bind(id)
        .bind(title)
        .bind(body)
        .execute(pool)
        .await?;
    Ok(())
}

/// Record that the gate of event `id` was checked now, with the reason no
/// run was created (`None` when one was).
pub async fn set_gate_checked(pool: &SqlitePool, id: i64, note: Option<&str>) -> Result<()> {
    sqlx::query("UPDATE events SET gate_checked_at = ?2, gate_note = ?3 WHERE id = ?1")
        .bind(id)
        .bind(crate::timestamp::now())
        .bind(note)
        .execute(pool)
        .await?;
    Ok(())
}

/// Newest first.
pub async fn list_events(pool: &SqlitePool, limit: i64) -> Result<Vec<Event>> {
    let rows = sqlx::query(&format!("SELECT {EVENT_COLUMNS} FROM events ORDER BY last_seen_at DESC LIMIT ?1"))
        .bind(limit)
        .fetch_all(pool)
        .await?;
    rows.iter().map(event_from_row).collect()
}

// ── runs ────────────────────────────────────────────────────────────────

// The doc comments of the five wire types below (WorkRun, WorkMessage,
// WorkPlanVersion, WorkTransition, WorkRunTask) are copied into the
// generated TypeScript.
/// One run (`#id`). `stage` is the text form of
/// [`super::run_state::RunState`]; the dashboard narrows it to a union.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, ts_rs::TS)]
#[ts(export, rename = "WorkRun")]
pub struct Run {
    #[ts(type = "number")]
    pub id: i64,
    #[ts(type = "number")]
    pub event_id: i64,
    /// `owner/name` of the configured repo the item works on.
    pub repo: String,
    pub title: String,
    pub stage: String,
    /// The stage a failed item failed in (what `retry` resumes).
    pub failed_stage: Option<String>,
    pub error: Option<String>,
    /// The effective class after the eval: `simple`, `complex`, `feature`.
    pub classification: Option<String>,
    /// [`super::planning::EvalResult`] as JSON (runs created before
    /// migration 25; nothing writes it any more).
    pub eval_json: Option<String>,
    /// The latest plan the lead proposed (rendered by code).
    pub plan_draft: Option<String>,
    #[ts(type = "number")]
    pub plan_version: i64,
    /// The plan the operator approved: the implementation brief.
    pub approved_plan: Option<String>,
    #[ts(type = "number | null")]
    pub approved_version: Option<i64>,
    pub approved_at: Option<String>,
    pub approved_via: Option<String>,
    pub branch: Option<String>,
    /// The item's git worktree (under the configured work dir).
    pub worktree: Option<String>,
    /// The branch pull requests target.
    pub base_ref: Option<String>,
    /// The implementation agent's final message.
    pub impl_summary: Option<String>,
    /// The commit Nucleus collected from the item's clone (the agent's
    /// commits plus its uncommitted changes); exactly this commit is pushed.
    pub head_sha: Option<String>,
    /// `passed`, `failed`, `timeout` or `not_run` (Nucleus's own run).
    pub tests_status: Option<String>,
    pub tests_output: Option<String>,
    pub pr_url: Option<String>,
    /// The pull request link on the issue: `none` (not posted yet),
    /// `posted`, or `skipped` (the event's source has no reply channel).
    pub comment_state: String,
    pub comment_url: Option<String>,
    /// The random operation id of the issue comment (stored before it is
    /// posted; its marker line finds an earlier post after a crash).
    pub comment_op: Option<String>,
    /// Whether the item has a WhatsApp thread: `none` (nothing sent yet) or
    /// `dm` (its notices go to the operator's DM, marked `#<n>`).
    pub surface: String,
    /// The stage task running now.
    pub current_task_id: Option<String>,
    /// The task the next stage task names as its parent.
    pub last_task_id: Option<String>,
    /// Consecutive failed attempts of the current step (a fetch, a push);
    /// the item fails at 3.
    #[ts(type = "number")]
    pub step_errors: i64,
    pub created_at: String,
    pub updated_at: String,
    pub closed_at: Option<String>,
    /// The event's title and body when the gate was satisfied: the only
    /// issue text any brief uses.
    pub rev_title: Option<String>,
    pub rev_body: Option<String>,
    /// [`super::event::revision_hash`] of `rev_title` and `rev_body`. The
    /// item goes `stale` when the source's text no longer matches it.
    pub revision_hash: Option<String>,
    /// The source event that opened the gate (GitHub: `labeled:<id>` or
    /// `reopened:<id>`; `accept:<time>` for runs made by `nucleus events emit --accept`,
    /// removed in ADR-049 C11).
    pub gate_event_id: Option<String>,
    /// The label event the gate depends on (`labeled:<id>`).
    pub label_event_id: Option<String>,
    /// Who set the gate (GitHub: the collaborator who added the label).
    pub gate_actor: Option<String>,
    pub gate_at: Option<String>,
    /// Why the item stopped as `stale`.
    pub stale_reason: Option<String>,
    /// The base commit the item's clone started from.
    pub base_sha: Option<String>,
    /// The commit Nucleus last pushed to the item's branch.
    pub pushed_sha: Option<String>,
    /// The stage a held item was held in (a release returns there).
    pub hold_stage: Option<String>,
    /// The hidden-content findings the item was last held for
    /// ([`super::hidden::Finding`] list, JSON).
    pub hold_json: Option<String>,
    /// [`super::hidden::fingerprint`] of what the findings were computed on.
    pub hold_hash: Option<String>,
    pub held_at: Option<String>,
    /// The fingerprint the operator released: the item continues while the
    /// hidden content it carries is exactly this.
    pub released_hash: Option<String>,
    pub released_at: Option<String>,
    pub released_via: Option<String>,
    /// The length of the latest proposed plan when it was refused for being
    /// longer than [`super::briefs::PLAN_LIMIT`]; `None` when the latest
    /// reply was accepted. Not part of
    /// the dashboard's wire type (the thread shows the refusal).
    #[serde(skip)]
    pub plan_refused_chars: Option<i64>,
    /// Refinement replies refused in a row for their plan's length.
    #[serde(skip)]
    pub plan_refusals: i64,
    /// The result mode of the latest plan version of a run on the run
    /// states (`merge`, `branch`, `draft_pr`), from its validated plan;
    /// `draft_pr` for a text plan kept by migration 25 (the mode its
    /// approval gives); `None` without a plan. The dashboard's decision
    /// board reads it.
    pub plan_result_mode: Option<String>,
}

impl Run {
    /// The run's state; `None` for a stage this build does not know.
    pub fn run_state(&self) -> Option<RunState> {
        RunState::parse(&self.stage)
    }

    /// `#12`.
    pub fn tag(&self) -> String {
        format!("#{}", self.id)
    }
}

/// A message of an item's thread.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, ts_rs::TS)]
#[ts(export, rename = "WorkMessage")]
pub struct RunMessage {
    #[ts(type = "number")]
    pub id: i64,
    #[ts(type = "number")]
    pub run_id: i64,
    pub at: String,
    /// `operator`, `agent` or `nucleus`.
    pub author: String,
    /// `whatsapp`, `dashboard`, `cli` or `pipeline`.
    pub via: String,
    pub body: String,
    /// An operator message no lead turn has read yet.
    #[ts(type = "number")]
    pub pending_agent: i64,
    pub read_by_task: Option<String>,
    /// `null` (its notice is still to be sent), `queued` (the notice is in
    /// the outbound queue), or `none` (nothing is sent for it).
    pub wa_state: Option<String>,
    /// The short, code-owned notice this message sends to the operator's
    /// WhatsApp DM (never the body). Not part of the dashboard's wire type.
    #[serde(skip)]
    pub notice: Option<String>,
    /// The plan version an agent reply proposed. The plan itself lives in
    /// `plan_versions`; the reply is stored without it (replies stored
    /// before that change still carry it between the `── plan vN ──`
    /// lines). The dashboard shows one compact line for it.
    #[ts(type = "number | null")]
    pub plan_version: Option<i64>,
    /// A Nucleus note's longer part (its body is one short line), shown
    /// collapsed. `null` for other messages and older notes.
    pub details: Option<String>,
    /// Why its notice waits (`viewed:<stage>:<plan version>`) or was dropped
    /// (`obsolete`). Not part of the wire type.
    #[serde(skip)]
    #[ts(skip)]
    pub wa_hold: Option<String>,
}

/// Longest first line of a Nucleus note; the rest goes to `details`.
pub const NOTE_LINE_CHARS: usize = 160;

/// A Nucleus note as one short line and its details: the first line, cut
/// at a word boundary after at most [`NOTE_LINE_CHARS`] characters, and
/// everything else (the cut part first).
pub fn split_note(text: &str) -> (String, Option<String>) {
    let text = text.trim();
    let (first, rest) = match text.split_once('\n') {
        Some((f, r)) => (f.trim_end(), r.trim()),
        None => (text, ""),
    };
    let (line, cut) = if first.chars().count() > NOTE_LINE_CHARS {
        let head: String = first.chars().take(NOTE_LINE_CHARS).collect();
        let at = head.rfind(' ').filter(|i| *i > NOTE_LINE_CHARS / 2).unwrap_or(head.len());
        (format!("{}…", head[..at].trim_end()), first[at..].trim().to_string())
    } else {
        (first.to_string(), String::new())
    };
    let details = [cut.as_str(), rest].iter().filter(|p| !p.is_empty()).copied().collect::<Vec<_>>().join("\n\n");
    (line, (!details.is_empty()).then_some(details))
}

/// One accepted plan version of an item, whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow, ts_rs::TS)]
#[ts(export, rename = "WorkPlanVersion")]
pub struct PlanVersion {
    #[ts(type = "number")]
    pub version: i64,
    pub text: String,
    /// When the lead proposed it.
    pub at: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow, ts_rs::TS)]
#[ts(export, rename = "WorkTransition")]
pub struct RunTransition {
    #[ts(type = "number")]
    pub id: i64,
    #[ts(type = "number")]
    pub run_id: i64,
    pub at: String,
    pub from_stage: Option<String>,
    pub to_stage: String,
    pub reason: String,
}

/// A task of a run (oldest first).
#[derive(Debug, Clone, Serialize, sqlx::FromRow, ts_rs::TS)]
#[ts(export, rename = "WorkRunTask")]
pub struct RunTask {
    #[ts(type = "number")]
    pub run_id: i64,
    pub task_id: String,
    pub stage: String,
    pub created_at: String,
}

const RUN_COLUMNS: &str = "id, event_id, repo, title, stage, failed_stage, error, classification, eval_json, \
    plan_draft, plan_version, approved_plan, approved_version, approved_at, approved_via, branch, \
    (SELECT it.clone_path FROM items it WHERE it.run_id = runs.id AND (SELECT COUNT(*) FROM items c WHERE c.run_id = runs.id) = 1) AS worktree, \
    base_ref, impl_summary, \
    (SELECT it.head_sha FROM items it WHERE it.run_id = runs.id AND (SELECT COUNT(*) FROM items c WHERE c.run_id = runs.id) = 1) AS head_sha, \
    tests_status, tests_output, pr_url, comment_state, comment_url, comment_op, \
    surface, current_task_id, last_task_id, step_errors, \
    created_at, updated_at, closed_at, rev_title, rev_body, revision_hash, gate_event_id, label_event_id, \
    gate_actor, gate_at, stale_reason, base_sha, pushed_sha, hold_stage, hold_json, hold_hash, held_at, \
    released_hash, released_at, released_via, plan_refused_chars, plan_refusals, \
    (SELECT COALESCE(json_extract(p.plan_json, '$.result_mode'), 'draft_pr') FROM plan_versions p WHERE p.run_id = runs.id AND p.version = runs.plan_version) \
    AS plan_result_mode";

/// What a new run is bound to: the event's revision and the gate event.
#[derive(Debug, Clone)]
pub struct NewRun<'a> {
    pub event: &'a Event,
    pub repo: &'a str,
    pub rev_title: &'a str,
    pub rev_body: &'a str,
    pub gate_event_id: &'a str,
    pub label_event_id: Option<&'a str>,
    pub gate_actor: &'a str,
    pub gate_at: &'a str,
}

/// Create a run for an accepted event, in the `queued` stage, bound to
/// the given revision and gate event. Returns `None` when the event
/// already has an open run or a run for this gate event.
pub async fn create_run(pool: &SqlitePool, n: &NewRun<'_>) -> Result<Option<Run>> {
    let now = crate::timestamp::now();
    let hash = super::event::revision_hash(n.rev_title, n.rev_body);
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let res = sqlx::query(
        "INSERT OR IGNORE INTO runs (event_id, repo, title, stage, created_at, updated_at, rev_title, rev_body,
                                      revision_hash, gate_event_id, label_event_id, gate_actor, gate_at)
         VALUES (?1, ?2, ?3, 'queued', ?4, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )
    .bind(n.event.id)
    .bind(n.repo)
    .bind(super::clip(n.rev_title, 200))
    .bind(&now)
    .bind(n.rev_title)
    .bind(n.rev_body)
    .bind(&hash)
    .bind(n.gate_event_id)
    .bind(n.label_event_id)
    .bind(n.gate_actor)
    .bind(n.gate_at)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() == 0 {
        return Ok(None);
    }
    let id = res.last_insert_rowid();
    sqlx::query(
        "INSERT INTO run_transitions (run_id, at, from_stage, to_stage, reason) VALUES (?1, ?2, NULL, 'queued', ?3)",
    )
    .bind(id)
    .bind(&now)
    .bind(format!(
        "accepted {} event {} (gate {} by {})",
        n.event.source, n.event.external_id, n.gate_event_id, n.gate_actor
    ))
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE events SET gate_checked_at = ?2, gate_note = NULL WHERE id = ?1")
        .bind(n.event.id)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(run(pool, id).await?))
}

pub async fn run(pool: &SqlitePool, id: i64) -> Result<Run> {
    sqlx::query_as(&format!("SELECT {RUN_COLUMNS} FROM runs WHERE id = ?1 AND error IS NOT '{pending}'", pending = crate::swarm::changes::TRANSFER_PENDING))
        .bind(id)
        .fetch_optional(pool)
        .await?
        .with_context(|| format!("no item #{id}"))
}

/// The event's open run (not closed, cancelled or stale), if any.
pub async fn open_run_for_event(pool: &SqlitePool, event_id: i64) -> Result<Option<Run>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {RUN_COLUMNS} FROM runs WHERE event_id = ?1 AND stage NOT IN {terminal} AND error IS NOT '{pending}'",
        terminal = RunState::terminal_sql(), pending = crate::swarm::changes::TRANSFER_PENDING
    ))
    .bind(event_id)
    .fetch_optional(pool)
    .await?)
}

/// Every run of an event, oldest first.
pub async fn runs_for_event(pool: &SqlitePool, event_id: i64) -> Result<Vec<Run>> {
    Ok(sqlx::query_as(&format!("SELECT {RUN_COLUMNS} FROM runs WHERE event_id = ?1 AND error IS NOT ?2 ORDER BY id"))
        .bind(event_id)
        .bind(crate::swarm::changes::TRANSFER_PENDING)
        .fetch_all(pool)
        .await?)
}

/// Ids of the runs a tick advances (not in a terminal stage).
pub async fn active_run_ids(pool: &SqlitePool) -> Result<Vec<i64>> {
    Ok(sqlx::query_scalar(&format!("SELECT id FROM runs WHERE stage NOT IN {} AND error IS NOT ?1 ORDER BY id", RunState::terminal_sql()))
        .bind(crate::swarm::changes::TRANSFER_PENDING)
        .fetch_all(pool)
        .await?)
}

/// Newest first. `open_only` leaves out closed and cancelled runs, and
/// stale runs that a newer run of the same event replaced (a stale run
/// waits for the operator until then).
pub async fn list_runs(pool: &SqlitePool, open_only: bool, limit: i64) -> Result<Vec<Run>> {
    let filter = if open_only {
        "AND stage NOT IN ('closed','cancelled','merged','not_merged') AND NOT (stage = 'stale' AND EXISTS \
         (SELECT 1 FROM runs b WHERE b.event_id = runs.event_id AND b.id > runs.id AND b.error IS NOT ?2))"
    } else {
        ""
    };
    Ok(sqlx::query_as(&format!("SELECT {RUN_COLUMNS} FROM runs WHERE error IS NOT ?2 {filter} ORDER BY id DESC LIMIT ?1"))
        .bind(limit)
        .bind(crate::swarm::changes::TRANSFER_PENDING)
        .fetch_all(pool)
        .await?)
}

/// Runs whose pull request was closed without a merge less than `days`
/// days ago: the review poll still reads them.
pub async fn not_merged_watch_ids(pool: &SqlitePool, days: i64) -> Result<Vec<i64>> {
    let since = (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    Ok(sqlx::query_scalar("SELECT id FROM runs WHERE stage = 'not_merged' AND closed_at > ?1 ORDER BY id")
        .bind(since)
        .fetch_all(pool)
        .await?)
}

/// Runs merged in the last `days` days that have no recorded revert yet
/// (the review poll looks for a merged pull request that reverts them).
pub async fn merged_watch_ids(pool: &SqlitePool, days: i64) -> Result<Vec<i64>> {
    let since = (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    Ok(sqlx::query_scalar(
        "SELECT i.id FROM runs i
          WHERE i.stage = 'merged' AND i.closed_at > ?1 AND i.pr_url IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM meta m WHERE m.key = 'revert:' || i.id)
          ORDER BY i.id",
    )
    .bind(since)
    .fetch_all(pool)
    .await?)
}

/// Runs that reached `merged` or `not_merged` in the last `days` days and
/// have no ADR-042 work-log entry for that result yet.
pub async fn work_log_pending_ids(pool: &SqlitePool, days: i64) -> Result<Vec<i64>> {
    let since = (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    Ok(sqlx::query_scalar(
        "SELECT i.id FROM runs i
          WHERE i.stage IN ('merged', 'not_merged') AND i.closed_at > ?1
            AND NOT EXISTS (SELECT 1 FROM meta m WHERE m.key = 'worklog:' || i.id || ':' || i.stage)
          ORDER BY i.id",
    )
    .bind(since)
    .fetch_all(pool)
    .await?)
}

/// Record that notice `message_id` waits: `hold` names why and what it was
/// about (`viewed:<stage>:<plan version>`).
pub async fn set_wa_hold(pool: &SqlitePool, message_id: i64, hold: &str) -> Result<()> {
    sqlx::query("UPDATE run_messages SET wa_hold = ?2 WHERE id = ?1 AND wa_state IS NULL")
        .bind(message_id)
        .bind(hold)
        .execute(pool)
        .await?;
    Ok(())
}

/// A waiting notice no longer applies (the operator acted on its event):
/// it is not sent.
pub async fn drop_wa_notice(pool: &SqlitePool, message_id: i64) -> Result<()> {
    sqlx::query("UPDATE run_messages SET wa_state = 'none', wa_hold = 'obsolete' WHERE id = ?1 AND wa_state IS NULL")
        .bind(message_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// True when the operator wrote in run `id`'s thread after message
/// `after`.
pub async fn operator_wrote_after(pool: &SqlitePool, id: i64, after: i64) -> Result<bool> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM run_messages WHERE run_id = ?1 AND author = 'operator' AND id > ?2")
        .bind(id)
        .bind(after)
        .fetch_one(pool)
        .await?;
    Ok(n > 0)
}

/// Record that the operator has run `id`'s dashboard page open now.
/// Returns false for an unknown run.
pub async fn mark_viewed(pool: &SqlitePool, id: i64) -> Result<bool> {
    let res = sqlx::query("UPDATE runs SET last_viewed_at = ?2 WHERE id = ?1 AND error IS NOT ?3")
        .bind(id)
        .bind(crate::timestamp::now())
        .bind(crate::swarm::changes::TRANSFER_PENDING)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() == 1)
}

/// True when run `id`'s dashboard page was open within the last `secs`
/// seconds.
pub async fn viewed_within(pool: &SqlitePool, id: i64, secs: i64) -> Result<bool> {
    let at: Option<String> =
        sqlx::query_scalar("SELECT last_viewed_at FROM runs WHERE id = ?1").bind(id).fetch_optional(pool).await?.flatten();
    Ok(at
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok())
        .is_some_and(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds() < secs))
}

/// The session a run task was dispatched with (ADR-049 C2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChoiceRole {
    Lead,
    Builder,
    Reviewer,
}

impl ChoiceRole {
    pub fn as_str(self) -> &'static str {
        match self {
            ChoiceRole::Lead => "lead",
            ChoiceRole::Builder => "builder",
            ChoiceRole::Reviewer => "reviewer",
        }
    }
}

/// Record a choice made at dispatch (`level_choices`), in one transaction
/// with, for a lead turn, the run's `lead_runner` and `lead_model`.
pub async fn record_choice(
    pool: &SqlitePool,
    run_id: i64,
    item_id: Option<i64>,
    task_id: &str,
    role: ChoiceRole,
    level: &str,
    choice: &crate::models::Choice,
) -> Result<()> {
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "INSERT INTO level_choices (run_id, item_id, task_id, role, level, provider, runner, model, position, why, chosen_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )
    .bind(run_id)
    .bind(item_id)
    .bind(task_id)
    .bind(role.as_str())
    .bind(level)
    .bind(&choice.provider)
    .bind(choice.runner.as_str())
    .bind(choice.model_label())
    .bind(choice.position as i64)
    .bind(&choice.why)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    if role == ChoiceRole::Lead {
        sqlx::query("UPDATE runs SET lead_runner = ?2, lead_model = ?3 WHERE id = ?1")
            .bind(run_id)
            .bind(choice.runner.as_str())
            .bind(choice.model_label())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The entries skipped for the next session of `role` (review C2-01):
/// the (provider, model) of every earlier choice of the same session slot
/// whose model could not start. A builder's slot is its item; a lead's and
/// a reviewer's is the run.
pub async fn skipped_choices(pool: &SqlitePool, run_id: i64, item_id: Option<i64>, role: ChoiceRole) -> Result<Vec<(String, String)>> {
    let rows: Vec<(Option<String>, String)> = sqlx::query_as(
        "SELECT provider, model FROM level_choices
          WHERE run_id = ?1 AND role = ?2 AND item_id IS ?3 AND outcome = 'unavailable'",
    )
    .bind(run_id)
    .bind(role.as_str())
    .bind(item_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(p, m)| (p.unwrap_or_default(), m)).collect())
}

/// The runners recorded for run `run_id`'s builders (ADR-049 C3, the
/// reviewer rule): every builder choice whose session was not refused
/// before it started (`outcome` `unavailable` or `on_node`).
pub async fn builder_runners(pool: &SqlitePool, run_id: i64) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT runner FROM level_choices WHERE run_id = ?1 AND role = 'builder'
            AND (outcome IS NULL OR outcome NOT IN ('unavailable', 'on_node')) ORDER BY runner",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await?)
}

/// Record how the chosen session of task `task_id` ended (`None` while it
/// runs) and the model that answered (first write wins).
pub async fn settle_choice(pool: &SqlitePool, task_id: &str, outcome: Option<&str>, answered_model: Option<&str>) -> Result<()> {
    sqlx::query(
        "UPDATE level_choices SET outcome = COALESCE(outcome, ?2), answered_model = COALESCE(answered_model, ?3) WHERE task_id = ?1",
    )
    .bind(task_id)
    .bind(outcome)
    .bind(answered_model)
    .execute(pool)
    .await?;
    Ok(())
}

/// The recorded choice of task `task_id` (its provider and model), if the
/// dispatcher made one.
pub async fn choice_of_task(pool: &SqlitePool, task_id: &str) -> Result<Option<(Option<String>, String)>> {
    Ok(sqlx::query_as("SELECT provider, model FROM level_choices WHERE task_id = ?1 ORDER BY id DESC LIMIT 1")
        .bind(task_id)
        .fetch_optional(pool)
        .await?)
}

fn wait_key(run_id: i64, role: ChoiceRole, item_id: Option<i64>) -> String {
    format!("{run_id}:{}:{}", role.as_str(), item_id.map(|i| i.to_string()).unwrap_or_default())
}

/// A session of run `run_id` waits: no entry of `level` is left that can
/// start (review C2-01). Kept until a choice is made for the same slot.
pub async fn set_choice_wait(pool: &SqlitePool, run_id: i64, item_id: Option<i64>, role: ChoiceRole, level: &str) -> Result<()> {
    sqlx::query("INSERT OR IGNORE INTO choice_waits (key, run_id, item_id, role, level, since) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")
        .bind(wait_key(run_id, role, item_id))
        .bind(run_id)
        .bind(item_id)
        .bind(role.as_str())
        .bind(level)
        .bind(crate::timestamp::now())
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn clear_choice_wait(pool: &SqlitePool, run_id: i64, item_id: Option<i64>, role: ChoiceRole) -> Result<()> {
    sqlx::query("DELETE FROM choice_waits WHERE key = ?1").bind(wait_key(run_id, role, item_id)).execute(pool).await?;
    Ok(())
}

/// A session that waits for a model (`choice_waits`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ChoiceWait {
    pub run_id: i64,
    pub item_id: Option<i64>,
    pub role: String,
    pub level: String,
    pub since: String,
}

/// The waiting sessions of runs that are not finished, oldest first.
pub async fn choice_waits(pool: &SqlitePool) -> Result<Vec<ChoiceWait>> {
    Ok(sqlx::query_as(
        "SELECT w.run_id, w.item_id, w.role, w.level, w.since FROM choice_waits w JOIN runs r ON r.id = w.run_id
          WHERE r.stage IN ('planning', 'building', 'reviewing') ORDER BY w.since",
    )
    .fetch_all(pool)
    .await?)
}

/// Record a model that answered for an entry without `model` and is not in
/// its provider's `allowed` list (review C2-05), once per model id.
pub async fn record_unlisted_model(pool: &SqlitePool, model: &str, provider: &str, task_id: &str) -> Result<()> {
    sqlx::query("INSERT OR IGNORE INTO unlisted_models (model, provider, task_id, seen_at) VALUES (?1, ?2, ?3, ?4)")
        .bind(model)
        .bind(provider)
        .bind(task_id)
        .bind(crate::timestamp::now())
        .execute(pool)
        .await?;
    Ok(())
}

/// An unlisted model (`unlisted_models`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UnlistedModel {
    pub id: i64,
    pub model: String,
    pub provider: String,
    pub task_id: String,
    pub seen_at: String,
}

pub async fn unlisted_models(pool: &SqlitePool) -> Result<Vec<UnlistedModel>> {
    Ok(sqlx::query_as("SELECT id, model, provider, task_id, seen_at FROM unlisted_models ORDER BY id").fetch_all(pool).await?)
}

/// A recorded choice (`level_choices`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct LevelChoice {
    pub run_id: i64,
    pub item_id: Option<i64>,
    pub task_id: String,
    pub role: String,
    pub level: String,
    pub provider: Option<String>,
    pub runner: String,
    pub model: String,
    pub position: i64,
    pub why: String,
    pub chosen_at: String,
}

/// Every choice of run `run_id`, oldest first.
pub async fn level_choices(pool: &SqlitePool, run_id: i64) -> Result<Vec<LevelChoice>> {
    Ok(sqlx::query_as(
        "SELECT run_id, item_id, task_id, role, level, provider, runner, model, position, why, chosen_at
           FROM level_choices WHERE run_id = ?1 ORDER BY id",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await?)
}

/// The latest choice per level, over every run (`nucleus models show`).
pub async fn latest_choices(pool: &SqlitePool) -> Result<Vec<LevelChoice>> {
    Ok(sqlx::query_as(
        "SELECT run_id, item_id, task_id, role, level, provider, runner, model, position, why, chosen_at
           FROM level_choices WHERE id IN (SELECT MAX(id) FROM level_choices GROUP BY level) ORDER BY level",
    )
    .fetch_all(pool)
    .await?)
}

/// The model a session started with, in words (review C2-09): the model
/// that answered once it is known, with the recorded (requested) one when
/// they differ; the recorded one before.
pub fn started_model(recorded: &str, answered: Option<&str>) -> String {
    match answered {
        Some(a) if recorded == crate::models::DEFAULT_MODEL || !crate::models::answered_matches(recorded, a) => {
            format!("{a} (requested {recorded})")
        }
        Some(a) => a.to_string(),
        None => recorded.to_string(),
    }
}

/// The runner and model of each item of run `run_id`, by item id: the
/// latest choice made for it at dispatch with the model that answered
/// ([`started_model`]), else (an item from before the table) the recorded
/// builder's runner and model; `None` parts are not recorded.
pub async fn item_sessions(pool: &SqlitePool, run_id: i64) -> Result<std::collections::HashMap<i64, (Option<String>, Option<String>)>> {
    let rows: Vec<(i64, Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT i.id, COALESCE(c.runner, i.builder_runner), COALESCE(c.model, i.builder_model), c.answered_model
           FROM items i LEFT JOIN level_choices c ON c.id = (SELECT MAX(id) FROM level_choices WHERE item_id = i.id)
          WHERE i.run_id = ?1",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id, r, m, a)| (id, (r, m.map(|m| started_model(&m, a.as_deref()))))).collect())
}

/// The lead's runner and model of run `id`: its latest lead choice with
/// the model that answered ([`started_model`]), else `runs.lead_runner`,
/// `lead_model`; `None` before its first lead turn. Read on its own, as
/// [`publication_lookup`] is.
pub async fn lead_choice(pool: &SqlitePool, id: i64) -> Result<Option<(String, String)>> {
    let latest: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT runner, model, answered_model FROM level_choices WHERE run_id = ?1 AND role = 'lead' ORDER BY id DESC LIMIT 1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .unwrap_or(None);
    if let Some((r, m, a)) = latest {
        return Ok(Some((r, started_model(&m, a.as_deref()))));
    }
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT lead_runner, lead_model FROM runs WHERE id = ?1").bind(id).fetch_optional(pool).await?;
    Ok(row.and_then(|(r, m)| Some((r?, m.unwrap_or_else(|| crate::models::DEFAULT_MODEL.into())))))
}

/// The old pull-request branch migration 26 marked run `id` with (review
/// P11-02), to be looked up before anything is published; `None` when
/// there is none. Read on its own, not as a `Run` column, so that a run
/// reads at every earlier schema version.
pub async fn publication_lookup(pool: &SqlitePool, id: i64) -> Result<Option<String>> {
    Ok(sqlx::query_scalar("SELECT publication_lookup FROM runs WHERE id = ?1").bind(id).fetch_optional(pool).await?.flatten())
}

/// The source of every event (`github`, `cli`, …), by event id: the run
/// list's source filter.
pub async fn event_sources(pool: &SqlitePool) -> Result<std::collections::HashMap<i64, String>> {
    let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id, source FROM events").fetch_all(pool).await?;
    Ok(rows.into_iter().collect())
}

/// A column value for [`advance`] / [`update`].
#[derive(Debug, Clone)]
pub enum Val {
    Text(Option<String>),
    Int(Option<i64>),
}

impl From<&str> for Val {
    fn from(s: &str) -> Self {
        Val::Text(Some(s.to_string()))
    }
}
impl From<String> for Val {
    fn from(s: String) -> Self {
        Val::Text(Some(s))
    }
}
impl From<Option<String>> for Val {
    fn from(s: Option<String>) -> Self {
        Val::Text(s)
    }
}
impl From<i64> for Val {
    fn from(n: i64) -> Self {
        Val::Int(Some(n))
    }
}

/// Columns [`advance`] and [`update`] may set. `stage`, `id`, `event_id`,
/// `created_at` are not among them.
const SETTABLE: &[&str] = &[
    "failed_stage",
    "error",
    "classification",
    "eval_json",
    "plan_draft",
    "plan_version",
    "approved_plan",
    "approved_version",
    "approved_at",
    "approved_via",
    "branch",
    "base_ref",
    "impl_summary",
    "tests_status",
    "tests_output",
    "pr_url",
    "comment_state",
    "comment_url",
    "comment_op",
    "surface",
    "current_task_id",
    "last_task_id",
    "step_errors",
    "title",
    "closed_at",
    "stale_reason",
    "base_sha",
    "pushed_sha",
    "pushed_at",
    "pr_opened_at",
    "comment_posted_at",
    "hold_stage",
    "hold_json",
    "hold_hash",
    "held_at",
    "released_hash",
    "released_at",
    "released_via",
    "plan_refused_chars",
    "plan_refusals",
    "publication_lookup",
    "review_refusals",
    "push_intent",
    "push_target",
    "result_applied",
    "forced_reason",
    "merged_sha",
    "merged_at",
];

fn set_clause(set: &[(&str, Val)], first_param: usize) -> Result<String> {
    let mut parts = Vec::new();
    for (i, (col, _)) in set.iter().enumerate() {
        if !SETTABLE.contains(col) {
            bail!("item column {col:?} cannot be set");
        }
        parts.push(format!("{col} = ?{}", first_param + i));
    }
    Ok(parts.join(", "))
}

fn bind_vals<'q>(
    mut q: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>>,
    set: &'q [(&str, Val)],
) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>> {
    for (_, v) in set {
        q = match v {
            Val::Text(t) => q.bind(t.clone()),
            Val::Int(n) => q.bind(*n),
        };
    }
    q
}

/// Mark operator message `cause` applied (and the confirmation it answered
/// settled) inside the caller's transaction.
async fn mark_applied(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, cause: Option<&str>) -> Result<()> {
    if let Some(c) = cause {
        let now = crate::timestamp::now();
        sqlx::query("UPDATE inbound_commands SET state = 'applied', error = NULL, updated_at = ?2 WHERE msg_ref = ?1")
            .bind(c)
            .bind(&now)
            .execute(&mut **tx)
            .await?;
        // The message was the answer to a confirmation: applying it settles
        // the question in the same transaction.
        sqlx::query("UPDATE confirmations SET state = 'confirmed', closed_at = ?2 WHERE answer_ref = ?1 AND state = 'pending'")
            .bind(c)
            .bind(&now)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Record that `task_id` is a run's task for `stage`.
pub async fn add_run_task(pool: &SqlitePool, run_id: i64, task_id: &str, stage: RunState) -> Result<()> {
    sqlx::query("INSERT OR IGNORE INTO run_tasks (run_id, task_id, stage, created_at) VALUES (?1, ?2, ?3, ?4)")
        .bind(run_id)
        .bind(task_id)
        .bind(stage.as_str())
        .bind(crate::timestamp::now())
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn run_tasks(pool: &SqlitePool, run_id: i64) -> Result<Vec<RunTask>> {
    Ok(sqlx::query_as("SELECT * FROM run_tasks WHERE run_id = ?1 ORDER BY created_at, task_id")
        .bind(run_id)
        .fetch_all(pool)
        .await?)
}

pub async fn transitions(pool: &SqlitePool, run_id: i64) -> Result<Vec<RunTransition>> {
    Ok(sqlx::query_as("SELECT * FROM run_transitions WHERE run_id = ?1 ORDER BY id")
        .bind(run_id)
        .fetch_all(pool)
        .await?)
}

// ── thread ───────────────────────────────────────────────────────────────

/// A new thread message.
pub struct NewMessage<'a> {
    pub author: &'a str,
    pub via: &'a str,
    pub body: &'a str,
    /// Unique reference from the message's origin (a WhatsApp message id):
    /// a second insert with the same reference is ignored.
    pub external_ref: Option<&'a str>,
    /// An operator message that the next lead turn must read.
    pub pending_agent: bool,
    /// The short notice sent to the operator's WhatsApp DM for this message;
    /// `None` sends nothing. The body itself never goes to WhatsApp.
    pub notice: Option<Notice>,
}

/// The three kinds of WhatsApp notice of a run (ADR-049 P13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    /// The run waits for the operator in planning: a plan to approve or a
    /// question of the lead. One per planning wait (per lead turn).
    PlanReady,
    /// The run stopped: held, failed or blocked. One per stop.
    Blocked,
    /// The run has its result: finished (a branch), in review (a draft
    /// pull request) or merged. One per run.
    Finished,
}

impl NoticeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            NoticeKind::PlanReady => "plan_ready",
            NoticeKind::Blocked => "blocked",
            NoticeKind::Finished => "finished",
        }
    }
}

/// What makes a notice distinct within its kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeKey {
    /// A key the caller knows (`lead:<task>`, `result`).
    Text(String),
    /// The id of the run's latest transition to held, failed or blocked,
    /// read in the transaction that stores the message: the stop the
    /// notice is about.
    LatestStop,
}

/// A notice with its kind and key. The unique index
/// `idx_run_notice (run_id, notice_kind, notice_key)` makes each one at most
/// once: a second message with the same kind and key is stored without its
/// notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub kind: NoticeKind,
    pub key: NoticeKey,
    pub text: String,
}

/// The key `NoticeKey::LatestStop` takes when the run has no stop yet: a
/// value, so that the unique index still applies (NULLs never collide).
const NO_STOP_KEY: &str = "no-stop";

/// Append a message to run `id`'s thread. Returns its id, or `None` when
/// `external_ref` was seen before.
pub async fn add_message(pool: &SqlitePool, id: i64, m: NewMessage<'_>) -> Result<Option<i64>> {
    add_message_caused(pool, id, m, None).await
}

/// [`add_message`] that also marks operator message `cause` applied, in
/// one transaction (a plain thread message is applied by being stored).
pub async fn add_message_caused(pool: &SqlitePool, id: i64, m: NewMessage<'_>, cause: Option<&str>) -> Result<Option<i64>> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let added = insert_message(&mut tx, id, &m, None).await?;
    mark_applied(&mut tx, cause).await?;
    tx.commit().await?;
    Ok(added)
}

async fn insert_message(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: i64,
    m: &NewMessage<'_>,
    plan_version: Option<i64>,
) -> Result<Option<i64>> {
    // A Nucleus note is stored as one short line and its details.
    let (body, details) = if m.author == "nucleus" { split_note(m.body) } else { (m.body.to_string(), None) };
    let insert = |notice: Option<&Notice>| {
        let (kind, key) = match notice.map(|n| (n.kind, &n.key)) {
            Some((k, NoticeKey::Text(t))) => (Some(k.as_str()), Some(t.clone())),
            Some((k, NoticeKey::LatestStop)) => (Some(k.as_str()), None),
            None => (None, None),
        };
        sqlx::query(
            "INSERT OR IGNORE INTO run_messages
                    (run_id, at, author, via, body, external_ref, pending_agent, wa_state, notice, plan_version, details, notice_kind, notice_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                     CASE WHEN ?12 IS NULL THEN NULL
                          ELSE COALESCE(?13, (SELECT CAST(MAX(id) AS TEXT) FROM run_transitions
                                               WHERE run_id = ?1 AND to_stage IN ('held', 'failed', 'blocked')), ?14) END)",
        )
        .bind(id)
        .bind(crate::timestamp::now())
        .bind(m.author)
        .bind(m.via)
        .bind(body.clone())
        .bind(m.external_ref)
        .bind(m.pending_agent as i64)
        .bind(if notice.is_some() { None } else { Some("none") })
        .bind(notice.map(|n| n.text.clone()))
        .bind(plan_version)
        .bind(details.clone())
        .bind(kind)
        .bind(key)
        .bind(NO_STOP_KEY)
    };
    let res = insert(m.notice.as_ref()).execute(&mut **tx).await?;
    if res.rows_affected() == 1 {
        return Ok(Some(res.last_insert_rowid()));
    }
    // Ignored: the same external reference was stored before, or this
    // notice's kind and key were (the unique index). The message is stored
    // without the notice; a repeated external reference is ignored again.
    if let Some(n) = &m.notice {
        let res = insert(None).execute(&mut **tx).await?;
        if res.rows_affected() == 1 {
            tracing::info!(run = id, kind = n.kind.as_str(), "work: a notice of this kind and key was sent before; the message is stored without it");
            return Ok(Some(res.last_insert_rowid()));
        }
    }
    Ok(None)
}

/// Every accepted plan version of run `id`, oldest first.
pub async fn plan_versions(pool: &SqlitePool, id: i64) -> Result<Vec<PlanVersion>> {
    Ok(sqlx::query_as("SELECT version, text, proposed_at AS at FROM plan_versions WHERE run_id = ?1 ORDER BY version")
        .bind(id)
        .fetch_all(pool)
        .await?)
}

/// The newest message of `thread` that a lead turn has still to read: an
/// operator message, or a Nucleus note that asks the lead to correct a
/// refused plan.
pub fn pending_agent_message(thread: &[RunMessage]) -> Option<i64> {
    thread
        .iter()
        .filter(|m| m.pending_agent == 1 && matches!(m.author.as_str(), "operator" | "nucleus"))
        .map(|m| m.id)
        .max()
}

/// Whether a planning run with no turn running waits for the operator
/// (ADR-036): the lead has answered at least once and nothing waits for
/// the lead. Otherwise the next work tick starts a lead turn. The planning
/// step and the "what needs you" view (ADR-046) both decide it here.
pub fn lead_waits_for_operator(thread: &[RunMessage]) -> bool {
    pending_agent_message(thread).is_none() && thread.iter().any(|m| m.author == "agent")
}

/// The states in which a run can wait for the operator (ADR-046).
pub const OPERATOR_STAGES: [RunState; 4] = [RunState::Planning, RunState::Held, RunState::Failed, RunState::Blocked];

/// Every run in one of [`OPERATOR_STAGES`], oldest first, without a cap.
pub async fn runs_in_operator_stages(pool: &SqlitePool) -> Result<Vec<Run>> {
    let stages = OPERATOR_STAGES.iter().map(|s| format!("'{}'", s.as_str())).collect::<Vec<_>>().join(",");
    Ok(sqlx::query_as(&format!("SELECT {RUN_COLUMNS} FROM runs WHERE stage IN ({stages}) AND error IS NOT ?1 ORDER BY id"))
        .bind(crate::swarm::changes::TRANSFER_PENDING)
        .fetch_all(pool)
        .await?)
}

/// Open the existing work database read-only without renaming anything:
/// work.db, or the legacy intake.db while it has not been adopted yet.
/// `None` when neither exists. For readers outside the pipeline (ADR-046).
pub async fn open_existing_read_only(workspace_root: &Path) -> Result<Option<SqlitePool>> {
    for rel in [super::WORK_DB_PATH, LEGACY_DB_PATH] {
        let path = workspace_root.join(rel);
        if path.exists() {
            return Ok(Some(crate::db::open_read_only(&path).await?));
        }
    }
    Ok(None)
}

pub async fn messages(pool: &SqlitePool, id: i64) -> Result<Vec<RunMessage>> {
    Ok(sqlx::query_as(
        "SELECT id, run_id, at, author, via, body, pending_agent, read_by_task, wa_state, notice, plan_version, details, wa_hold
           FROM run_messages WHERE run_id = ?1 ORDER BY id",
    )
    .bind(id)
    .fetch_all(pool)
    .await?)
}

/// Mark the pending operator messages up to `up_to` as read by `task_id`.
pub async fn mark_read(pool: &SqlitePool, id: i64, up_to: i64, task_id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE run_messages SET pending_agent = 0, read_by_task = ?3
          WHERE run_id = ?1 AND id <= ?2 AND pending_agent = 1",
    )
    .bind(id)
    .bind(up_to)
    .bind(task_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Messages a failed refinement turn had read become pending again.
pub async fn unread(pool: &SqlitePool, id: i64, task_id: &str) -> Result<()> {
    sqlx::query("UPDATE run_messages SET pending_agent = 1, read_by_task = NULL WHERE run_id = ?1 AND read_by_task = ?2")
        .bind(id)
        .bind(task_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Record that nothing is sent for thread message `message_id`.
pub async fn set_wa_none(pool: &SqlitePool, message_id: i64) -> Result<()> {
    sqlx::query("UPDATE run_messages SET wa_state = 'none' WHERE id = ?1 AND wa_state IS NULL")
        .bind(message_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_wa_queued(pool: &SqlitePool, message_id: i64, outbound: i64) -> Result<()> {
    sqlx::query("UPDATE run_messages SET wa_state = 'queued', wa_outbound = ?2 WHERE id = ?1")
        .bind(message_id)
        .bind(outbound)
        .execute(pool)
        .await?;
    Ok(())
}

// ── operator messages from WhatsApp ──────────────────────────────────────

/// Processing state of one operator message (`inbound_commands`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundState {
    /// `received`, `applied` or `failed`.
    pub state: String,
    pub attempts: i64,
}

impl InboundState {
    /// Applied, or failed for good: the watermark may move past it.
    pub fn is_final(&self) -> bool {
        self.state == "applied" || self.state == "failed"
    }
}

/// The notes of an operator message the work interpreter read and left to
/// the chat session (not a decision). Only such a message, or one the work
/// interpreter never read, may become an intake arrival (ADR-049 C12).
pub const FOR_THE_SESSION: [&str; 2] =
    ["nothing waits for a decision; the chat session answers", "not a decision for the pipeline now; the chat session answers"];

/// The note of an operator message intake took (ADR-049 C12).
pub const TAKEN_BY_INTAKE: &str = "taken by intake";

/// Rows intake claimed since `since` (`msg_ref`, the WhatsApp row id), for
/// the tick's check of claims without an arrival (review C12-04).
pub async fn intake_claims_since(pool: &SqlitePool, since: &str) -> Result<Vec<(String, i64)>> {
    Ok(sqlx::query_as("SELECT msg_ref, wa_row_id FROM inbound_commands WHERE error = ?1 AND updated_at >= ?2 ORDER BY updated_at")
        .bind(TAKEN_BY_INTAKE)
        .bind(since)
        .fetch_all(pool)
        .await?)
}

/// Claim operator DM message `msg_ref` for intake (ADR-049 C12): the one
/// rule that keeps a message from being taken by both the work interpreter
/// and intake. In one transaction: a message the work interpreter never
/// read is recorded final (`applied`, [`TAKEN_BY_INTAKE`]), so a later
/// `work interpret-latest` finds it interpreted and leaves it; a message it
/// read and left to the session ([`FOR_THE_SESSION`]) is marked taken; any
/// other state (handled as a decision or an answer, being handled, failed,
/// or taken by intake before) refuses. False when refused.
pub async fn claim_for_intake(pool: &SqlitePool, msg_ref: &str, row_id: i64, item_key: &str) -> Result<bool> {
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO inbound_commands (msg_ref, wa_row_id, item_key, state, attempts, error, received_at, updated_at)
         VALUES (?1, ?2, ?3, 'applied', 0, ?4, ?5, ?5)",
    )
    .bind(msg_ref)
    .bind(row_id)
    .bind(item_key)
    .bind(TAKEN_BY_INTAKE)
    .bind(&now)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    let taken = inserted
        || sqlx::query("UPDATE inbound_commands SET error = ?2, updated_at = ?3 WHERE msg_ref = ?1 AND state = 'applied' AND error IN (?4, ?5)")
            .bind(msg_ref)
            .bind(TAKEN_BY_INTAKE)
            .bind(&now)
            .bind(FOR_THE_SESSION[0])
            .bind(FOR_THE_SESSION[1])
            .execute(&mut *tx)
            .await?
            .rows_affected()
            == 1;
    tx.commit().await?;
    Ok(taken)
}

/// Record that operator message `msg_ref` (WhatsApp row `row_id`; 0 for a
/// message typed on the dashboard, which has no WhatsApp row) was read;
/// returns its state (a message read before keeps its state).
pub async fn inbound_receive(pool: &SqlitePool, msg_ref: &str, row_id: i64, item_key: &str) -> Result<InboundState> {
    let now = crate::timestamp::now();
    sqlx::query(
        "INSERT OR IGNORE INTO inbound_commands (msg_ref, wa_row_id, item_key, state, attempts, received_at, updated_at)
         VALUES (?1, ?2, ?3, 'received', 0, ?4, ?4)",
    )
    .bind(msg_ref)
    .bind(row_id)
    .bind(item_key)
    .bind(&now)
    .execute(pool)
    .await?;
    inbound_state(pool, msg_ref).await?.context("inbound message vanished")
}

pub async fn inbound_state(pool: &SqlitePool, msg_ref: &str) -> Result<Option<InboundState>> {
    let row: Option<(String, i64)> = sqlx::query_as("SELECT state, attempts FROM inbound_commands WHERE msg_ref = ?1")
        .bind(msg_ref)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|(state, attempts)| InboundState { state, attempts }))
}

/// Finish operator message `msg_ref` as `applied` or `failed` (a refused
/// command, or one that failed `max` times).
pub async fn inbound_finish(pool: &SqlitePool, msg_ref: &str, state: &str, error: Option<&str>) -> Result<()> {
    if !matches!(state, "applied" | "failed") {
        bail!("an inbound message ends applied or failed, not {state}");
    }
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE inbound_commands SET state = ?2, error = ?3, updated_at = ?4 WHERE msg_ref = ?1 AND state = 'received'")
        .bind(msg_ref)
        .bind(state)
        .bind(error)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE confirmations SET state = ?2, closed_at = ?3 WHERE answer_ref = ?1 AND state = 'pending'")
        .bind(msg_ref)
        .bind(if state == "applied" { "confirmed" } else { "refused" })
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

// ── confirmations ────────────────────────────────────────────────────────

/// A confirmation question (see [`SCHEMA_V4`]).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Confirmation {
    pub id: i64,
    pub scope: String,
    /// The run, or 0 for an intake confirmation.
    pub run_id: i64,
    pub decision: String,
    pub plan_version: Option<i64>,
    pub hold_hash: Option<String>,
    pub question: String,
    pub asked_by: String,
    pub answer_ref: Option<String>,
    pub state: String,
    pub created_at: String,
    pub expires_at: String,
    pub action_hash: Option<String>,
    /// The authorization epoch it was asked in (ADR-043 §4).
    pub epoch: i64,
    /// A question about intake arrival `arrival_id` (ADR-049 C12).
    pub arrival_id: Option<i64>,
}

const CONFIRMATION_COLUMNS: &str = "id, scope, COALESCE(run_id, 0) AS run_id, decision, plan_version, hold_hash, question, \
     asked_by, answer_ref, state, created_at, expires_at, action_hash, epoch, arrival_id";

/// What a new confirmation binds to.
pub struct NewConfirmation<'a> {
    pub scope: &'a str,
    /// The run, or `None` for an intake confirmation.
    pub run_id: Option<i64>,
    pub action_hash: Option<&'a str>,
    pub decision: &'a str,
    pub plan_version: Option<i64>,
    pub hold_hash: Option<&'a str>,
    pub question: &'a str,
    /// The operator message the question answers.
    pub asked_by: &'a str,
    pub expires_at: &'a str,
    /// The current authorization epoch (`authz_epoch::current`).
    pub epoch: u64,
    /// A question about intake arrival `arrival_id` (ADR-049 C12).
    pub arrival_id: Option<i64>,
}

/// Ask a confirmation: an earlier open question in the same scope is
/// replaced, the new one is stored, and the operator message that led to
/// it is marked applied, in one transaction.
pub async fn ask_confirmation(pool: &SqlitePool, c: &NewConfirmation<'_>) -> Result<i64> {
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE confirmations SET state = 'replaced', closed_at = ?2 WHERE scope = ?1 AND state = 'pending'")
        .bind(c.scope)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    let id = sqlx::query(
        "INSERT INTO confirmations (scope, run_id, decision, plan_version, hold_hash, question, asked_by, state, created_at, expires_at,
                                    action_hash, epoch, arrival_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?9, ?10, ?11, ?12)",
    )
    .bind(c.scope)
    .bind(c.run_id)
    .bind(c.decision)
    .bind(c.plan_version)
    .bind(c.hold_hash)
    .bind(c.question)
    .bind(c.asked_by)
    .bind(&now)
    .bind(c.expires_at)
    .bind(c.action_hash)
    .bind(epoch_i64(c.epoch)?)
    .bind(c.arrival_id)
    .execute(&mut *tx)
    .await?
    .last_insert_rowid();
    mark_applied(&mut tx, Some(c.asked_by)).await?;
    tx.commit().await?;
    Ok(id)
}

fn epoch_i64(epoch: u64) -> Result<i64> {
    i64::try_from(epoch).context("authorization epoch out of range")
}

/// The open question in `scope` that operator message `msg_ref` may answer:
/// pending, not expired at `now`, asked in the current authorization epoch
/// `epoch` (ADR-043 §4), and not being answered by another message.
pub async fn open_confirmation(pool: &SqlitePool, scope: &str, msg_ref: &str, now: &str, epoch: u64) -> Result<Option<Confirmation>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {CONFIRMATION_COLUMNS} FROM confirmations
          WHERE scope = ?1 AND state = 'pending' AND expires_at > ?3 AND (answer_ref IS NULL OR answer_ref = ?2) AND epoch = ?4
          ORDER BY id DESC LIMIT 1"
    ))
    .bind(scope)
    .bind(msg_ref)
    .bind(now)
    .bind(epoch_i64(epoch)?)
    .fetch_optional(pool)
    .await?)
}

/// Close every open question created before `epoch_started_at` (ADR-043
/// §4: a restore of snapshots starts a new authorization epoch, and the
/// confirmations outstanding at the restore are asked again).
pub async fn close_confirmations_before(pool: &SqlitePool, epoch_started_at: &str) -> Result<u64> {
    let r = sqlx::query(
        "UPDATE confirmations SET state = 'replaced', closed_at = ?2 WHERE state = 'pending' AND created_at < ?1",
    )
    .bind(epoch_started_at)
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?;
    Ok(r.rows_affected())
}

/// Pending questions in `scope` that expired before `now`: marked
/// `expired` and returned (the operator is told when he answers one late).
pub async fn expire_confirmations(pool: &SqlitePool, scope: &str, now: &str) -> Result<Vec<Confirmation>> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let rows: Vec<Confirmation> = sqlx::query_as(&format!(
        "SELECT {CONFIRMATION_COLUMNS} FROM confirmations WHERE scope = ?1 AND state = 'pending' AND expires_at <= ?2 ORDER BY id"
    ))
    .bind(scope)
    .bind(now)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("UPDATE confirmations SET state = 'expired', closed_at = ?2 WHERE scope = ?1 AND state = 'pending' AND expires_at <= ?2")
        .bind(scope)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(rows)
}

/// Record that operator message `msg_ref` is being applied as the answer
/// to confirmation `id`. False when the question is no longer open for it,
/// or was asked in another authorization epoch than `epoch` (ADR-043 §4).
pub async fn claim_confirmation(pool: &SqlitePool, id: i64, msg_ref: &str, epoch: u64) -> Result<bool> {
    let res = sqlx::query(
        "UPDATE confirmations SET answer_ref = ?2
          WHERE id = ?1 AND state = 'pending' AND (answer_ref IS NULL OR answer_ref = ?2) AND epoch = ?3",
    )
    .bind(id)
    .bind(msg_ref)
    .bind(epoch_i64(epoch)?)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// The operator answered no: the question is declined and his message
/// applied, in one transaction.
pub async fn decline_confirmation(pool: &SqlitePool, id: i64, msg_ref: &str) -> Result<()> {
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE confirmations SET state = 'declined', answer_ref = ?2, closed_at = ?3 WHERE id = ?1 AND state = 'pending'")
        .bind(id)
        .bind(msg_ref)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    mark_applied(&mut tx, Some(msg_ref)).await?;
    tx.commit().await?;
    Ok(())
}

/// The question was asked again (an answer to it could not be verified):
/// operator message `msg_ref`, whose reply carried the question again, is
/// now the one the next answer is checked against, and it is applied, in
/// one transaction. The question stays open with its expiry.
pub async fn reask_confirmation(pool: &SqlitePool, id: i64, msg_ref: &str) -> Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE confirmations SET asked_by = ?2 WHERE id = ?1 AND state = 'pending'")
        .bind(id)
        .bind(msg_ref)
        .execute(&mut *tx)
        .await?;
    mark_applied(&mut tx, Some(msg_ref)).await?;
    tx.commit().await?;
    Ok(())
}

/// A restore of database snapshots started a new authorization epoch
/// (ADR-043 §4): every confirmation question still open, answered or not,
/// is closed as `invalidated`, so no answer can apply a decision that was
/// asked for before the restore. The operator is asked again. Returns how
/// many were closed.
pub async fn invalidate_open_confirmations(pool: &SqlitePool) -> Result<u64> {
    let done = sqlx::query("UPDATE confirmations SET state = 'invalidated', closed_at = ?1 WHERE state = 'pending'")
        .bind(crate::timestamp::now())
        .execute(pool)
        .await?;
    Ok(done.rows_affected())
}

/// Another message came instead of an answer: the open questions in
/// `scope` are replaced.
pub async fn replace_confirmations(pool: &SqlitePool, scope: &str) -> Result<()> {
    sqlx::query("UPDATE confirmations SET state = 'replaced', closed_at = ?2 WHERE scope = ?1 AND state = 'pending' AND answer_ref IS NULL")
        .bind(scope)
        .bind(crate::timestamp::now())
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn confirmation(pool: &SqlitePool, id: i64) -> Result<Confirmation> {
    sqlx::query_as(&format!("SELECT {CONFIRMATION_COLUMNS} FROM confirmations WHERE id = ?1"))
        .bind(id)
        .fetch_optional(pool)
        .await?
        .with_context(|| format!("no confirmation {id}"))
}

/// Count a failed attempt at applying `msg_ref`; returns the new state.
pub async fn inbound_attempt_failed(pool: &SqlitePool, msg_ref: &str, error: &str) -> Result<InboundState> {
    sqlx::query("UPDATE inbound_commands SET attempts = attempts + 1, error = ?2, updated_at = ?3 WHERE msg_ref = ?1")
        .bind(msg_ref)
        .bind(error)
        .bind(crate::timestamp::now())
        .execute(pool)
        .await?;
    inbound_state(pool, msg_ref).await?.context("inbound message vanished")
}

// ── comment binding ──────────────────────────────────────────────────────

/// What [`bind_comment`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentBinding {
    /// First use: recorded.
    New,
    /// Used before with the same content.
    Same,
    /// Used before with different content: the run must not continue.
    Changed,
}

/// Bind run `id` to a trusted comment's content (by comment id). The
/// first use records its hash; a later use compares.
pub async fn bind_comment(pool: &SqlitePool, id: i64, comment_id: &str, author: &str, body_hash: &str) -> Result<CommentBinding> {
    let res = sqlx::query(
        "INSERT OR IGNORE INTO run_comments (run_id, comment_id, author, body_hash, recorded_at) VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(id)
    .bind(comment_id)
    .bind(author)
    .bind(body_hash)
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?;
    if res.rows_affected() == 1 {
        return Ok(CommentBinding::New);
    }
    let stored: String = sqlx::query_scalar("SELECT body_hash FROM run_comments WHERE run_id = ?1 AND comment_id = ?2")
        .bind(id)
        .bind(comment_id)
        .fetch_one(pool)
        .await?;
    Ok(if stored == body_hash { CommentBinding::Same } else { CommentBinding::Changed })
}

/// The ids of every comment run `id` used.
pub async fn bound_comments(pool: &SqlitePool, id: i64) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar("SELECT comment_id FROM run_comments WHERE run_id = ?1 ORDER BY comment_id")
        .bind(id)
        .fetch_all(pool)
        .await?)
}

// ── collaborators, meta ──────────────────────────────────────────────────

/// A cached collaborator decision younger than `max_age_secs`.
pub async fn cached_collaborator(pool: &SqlitePool, repo: &str, login: &str, max_age_secs: u64) -> Result<Option<bool>> {
    let row: Option<(i64, String)> =
        sqlx::query_as("SELECT trusted, checked_at FROM collaborators WHERE repo = ?1 AND login = ?2")
            .bind(repo.to_lowercase())
            .bind(login.to_lowercase())
            .fetch_optional(pool)
            .await?;
    Ok(row.and_then(|(trusted, at)| {
        let at = chrono::DateTime::parse_from_rfc3339(&at).ok()?;
        let age = chrono::Utc::now() - at.with_timezone(&chrono::Utc);
        (age.num_seconds() >= 0 && (age.num_seconds() as u64) < max_age_secs).then_some(trusted != 0)
    }))
}

pub async fn cache_collaborator(pool: &SqlitePool, repo: &str, login: &str, trusted: bool) -> Result<()> {
    sqlx::query(
        "INSERT INTO collaborators (repo, login, trusted, checked_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(repo, login) DO UPDATE SET trusted = excluded.trusted, checked_at = excluded.checked_at",
    )
    .bind(repo.to_lowercase())
    .bind(login.to_lowercase())
    .bind(trusted as i64)
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn meta(pool: &SqlitePool, key: &str) -> Result<Option<String>> {
    Ok(sqlx::query_scalar("SELECT value FROM meta WHERE key = ?1").bind(key).fetch_optional(pool).await?)
}

/// Remove every `revertpoll:<id>` row of a run the revert poll no longer
/// watches (`watched`): its poll time is not needed again (review L8).
pub async fn prune_revert_polls(pool: &SqlitePool, watched: &[i64]) -> Result<u64> {
    let keep: Vec<String> = watched.iter().map(|i| format!("'revertpoll:{i}'")).collect();
    let sql = if keep.is_empty() {
        "DELETE FROM meta WHERE key LIKE 'revertpoll:%'".to_string()
    } else {
        format!("DELETE FROM meta WHERE key LIKE 'revertpoll:%' AND key NOT IN ({})", keep.join(","))
    };
    Ok(sqlx::query(&sql).execute(pool).await?.rows_affected())
}

/// Every `meta` row whose key starts with `prefix` (no `%` or `_` in it),
/// ordered by key.
pub async fn meta_with_prefix(pool: &SqlitePool, prefix: &str) -> Result<Vec<(String, String)>> {
    if prefix.contains('%') || prefix.contains('_') {
        bail!("a meta prefix may not contain % or _");
    }
    Ok(sqlx::query_as("SELECT key, value FROM meta WHERE key LIKE ?1 || '%' ORDER BY key").bind(prefix).fetch_all(pool).await?)
}

pub async fn delete_meta(pool: &SqlitePool, key: &str) -> Result<()> {
    sqlx::query("DELETE FROM meta WHERE key = ?1").bind(key).execute(pool).await?;
    Ok(())
}

pub async fn set_meta(pool: &SqlitePool, key: &str, value: &str) -> Result<()> {
    sqlx::query("INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
        .bind(key)
        .bind(value)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn issue(n: u32, labels: &[&str], state: &str) -> NewEvent {
        NewEvent {
            source: "github".into(),
            external_id: format!("acme/widget#{n}"),
            project: Some("acme/widget".into()),
            kind: "issue".into(),
            title: format!("Issue {n}"),
            body: "body".into(),
            author: Some("someone".into()),
            labels: labels.iter().map(|s| s.to_string()).collect(),
            url: Some(format!("https://example.invalid/acme/widget/issues/{n}")),
            state: state.into(),
            created_at: Some("2026-09-20T10:00:00Z".into()),
            updated_at: Some("2026-09-20T10:00:00Z".into()),
            raw: serde_json::json!({ "number": n }),
            accepted: labels.contains(&"nucleus"),
        }
    }

    /// A run for `ev` bound to its current text, as the gate would.
    pub(crate) async fn new_run(pool: &SqlitePool, ev: &Event, gate: &str) -> Option<Run> {
        create_run(
            pool,
            &NewRun {
                event: ev,
                repo: "acme/widget",
                rev_title: &ev.title,
                rev_body: &ev.body,
                gate_event_id: gate,
                label_event_id: Some(gate),
                gate_actor: "maintainer",
                gate_at: "2026-09-20T10:05:00.000Z",
            },
        )
        .await
        .unwrap()
    }

    pub(crate) async fn temp_db() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let pool = open(dir.path()).await.unwrap();
        (dir, pool)
    }

    #[tokio::test]
    async fn events_are_deduplicated_by_source_and_external_id() {
        let (_d, pool) = temp_db().await;
        let (a, k, _) = upsert_event(&pool, &issue(1, &[], "open")).await.unwrap();
        assert_eq!(k, Upsert::Inserted);
        let (b, k, _) = upsert_event(&pool, &issue(1, &[], "open")).await.unwrap();
        assert_eq!((k, b.id), (Upsert::Unchanged, a.id));
        let (c, k, _) = upsert_event(&pool, &issue(1, &["nucleus"], "open")).await.unwrap();
        assert_eq!((k, c.id), (Upsert::Updated, a.id));
        assert!(c.accepted && c.labels == vec!["nucleus".to_string()]);
        // Same external id from another source is another event.
        let mut other = issue(1, &[], "open");
        other.source = "cli".into();
        let (d, k, _) = upsert_event(&pool, &other).await.unwrap();
        assert_eq!(k, Upsert::Inserted);
        assert_ne!(d.id, a.id);
        assert_eq!(list_events(&pool, 10).await.unwrap().len(), 2);
        // Timestamps are stored in the sortable form.
        assert_eq!(c.created_at.as_deref(), Some("2026-09-20T10:00:00.000Z"));
    }

    #[tokio::test]
    async fn invalid_events_are_refused() {
        let (_d, pool) = temp_db().await;
        let mut e = issue(1, &[], "open");
        e.source = "bad source".into();
        assert!(upsert_event(&pool, &e).await.is_err());
        let mut e = issue(1, &[], "open");
        e.state = "merged".into();
        assert!(upsert_event(&pool, &e).await.is_err());
        let mut e = issue(1, &[], "open");
        e.title = " ".into();
        assert!(upsert_event(&pool, &e).await.is_err());
    }

    #[tokio::test]
    async fn one_run_per_event_and_guarded_stage_changes() {
        use crate::work::run_state::{RunEvent as RE, Who};
        let (_d, pool) = temp_db().await;
        let (ev, _, _) = upsert_event(&pool, &issue(2, &["nucleus"], "open")).await.unwrap();
        let it = new_run(&pool, &ev, "labeled:1").await.unwrap();
        assert_eq!((it.run_state(), it.id), (Some(RunState::Queued), 1));
        assert_eq!(it.revision_hash.as_deref(), Some(super::super::event::revision_hash("Issue 2", "body").as_str()));
        assert!(new_run(&pool, &ev, "labeled:1").await.is_none(), "one item per gate event");
        assert!(new_run(&pool, &ev, "labeled:2").await.is_none(), "one open item per event");
        assert!(advance_run(&pool, it.id, RunState::Queued, RE::Prepared, Who::Code, "cloned", vec![], None).await.unwrap());
        // A second process that read `queued` loses.
        assert!(!advance_run(&pool, it.id, RunState::Queued, RE::Prepared, Who::Code, "cloned", vec![], None).await.unwrap());
        // Failing records the state and the error; retry clears them.
        assert!(advance_run(&pool, it.id, RunState::Planning, RE::StepFailed, Who::Code, "boom", vec![], None).await.unwrap());
        let it = run(&pool, it.id).await.unwrap();
        assert_eq!((it.run_state(), it.failed_stage.as_deref(), it.error.as_deref()), (Some(RunState::Failed), Some("planning"), Some("boom")));
        assert!(advance_run(&pool, it.id, RunState::Failed, RE::Retry { stopped_in: RunState::Planning }, Who::Operator, "retry", vec![], None).await.unwrap());
        let it = run(&pool, it.id).await.unwrap();
        assert_eq!((it.run_state(), it.failed_stage, it.error), (Some(RunState::Planning), None, None));
        // Unknown columns are refused; allowed ones set.
        assert!(update_run_in(&pool, it.id, RunState::Planning, vec![("stage", "closed".into())]).await.is_err());
        assert!(update_run_in(&pool, it.id, RunState::Planning, vec![("branch", "b".into())]).await.unwrap());
        assert!(!update_run_in(&pool, it.id, RunState::Queued, vec![("branch", "c".into())]).await.unwrap());
        assert!(advance_run(&pool, it.id, RunState::Planning, RE::Cancel, Who::Operator, "stop", vec![], None).await.unwrap());
        let it = run(&pool, it.id).await.unwrap();
        assert!(it.closed_at.is_some() && it.run_state() == Some(RunState::Cancelled));
        // A closed run lets a new gate event start a new run; the same
        // gate event never does.
        assert!(new_run(&pool, &ev, "labeled:1").await.is_none());
        let second = new_run(&pool, &ev, "reopened:9").await.unwrap();
        assert_eq!(second.id, 2);
        assert_eq!(open_run_for_event(&pool, ev.id).await.unwrap().unwrap().id, 2);
        assert_eq!(runs_for_event(&pool, ev.id).await.unwrap().len(), 2);
        let log = transitions(&pool, it.id).await.unwrap();
        let path: Vec<&str> = log.iter().map(|t| t.to_stage.as_str()).collect();
        assert_eq!(path, ["queued", "planning", "failed", "planning", "cancelled"]);
    }

    #[tokio::test]
    async fn thread_messages_dedup_and_read_marks() {
        let (_d, pool) = temp_db().await;
        let (ev, _, _) = upsert_event(&pool, &issue(3, &["nucleus"], "open")).await.unwrap();
        let it = new_run(&pool, &ev, "labeled:1").await.unwrap();
        let m = |r: Option<&'static str>| NewMessage {
            author: "operator",
            via: "whatsapp",
            body: "hi",
            external_ref: r,
            pending_agent: true,
            notice: None,
        };
        let a = add_message(&pool, it.id, m(Some("wa:1"))).await.unwrap();
        assert!(a.is_some());
        assert!(add_message(&pool, it.id, m(Some("wa:1"))).await.unwrap().is_none(), "same WhatsApp message");
        let b = add_message(&pool, it.id, m(None)).await.unwrap().unwrap();
        mark_read(&pool, it.id, a.unwrap(), "t1").await.unwrap();
        let all = messages(&pool, it.id).await.unwrap();
        assert_eq!(all.iter().map(|m| m.pending_agent).collect::<Vec<_>>(), [0, 1]);
        assert_eq!(all[0].wa_state.as_deref(), Some("none"));
        unread(&pool, it.id, "t1").await.unwrap();
        assert!(messages(&pool, it.id).await.unwrap().iter().all(|m| m.pending_agent == 1));
        set_wa_queued(&pool, b, 7).await.unwrap();
    }

    /// ADR-049 P13: each notice kind and key is sent at most once, by the
    /// unique index: a repeated notice leaves its message in the thread
    /// without a notice. Without the index both would go out.
    /// Review P11F-02: the constant readers check equals the highest
    /// migration.
    #[test]
    fn schema_version_is_the_highest_migration() {
        assert_eq!(Some(SCHEMA_VERSION), MIGRATIONS.iter().map(|m| m.version).max());
    }

    #[tokio::test]
    async fn a_notice_kind_and_key_is_sent_at_most_once_by_the_unique_index() {
        use crate::work::run_state::{RunEvent as RE, Who};
        let (_d, pool) = temp_db().await;
        let (ev, _, _) = upsert_event(&pool, &issue(3, &["nucleus"], "open")).await.unwrap();
        let it = new_run(&pool, &ev, "labeled:1").await.unwrap();
        let m = |kind: NoticeKind, key: NoticeKey, body: &'static str| NewMessage {
            author: "nucleus",
            via: "pipeline",
            body,
            external_ref: None,
            pending_agent: false,
            notice: Some(Notice { kind, key, text: format!("notice {body}") }),
        };
        let sent = |pool: SqlitePool| async move {
            messages(&pool, it.id).await.unwrap().into_iter().filter(|m| m.wa_state.is_none()).map(|m| m.body).collect::<Vec<_>>()
        };
        let fin = || NoticeKey::Text("result".into());
        add_message(&pool, it.id, m(NoticeKind::Finished, fin(), "one")).await.unwrap().unwrap();
        let again = add_message(&pool, it.id, m(NoticeKind::Finished, fin(), "two")).await.unwrap();
        assert!(again.is_some(), "the message itself is stored");
        // The same key of another kind is another notice.
        add_message(&pool, it.id, m(NoticeKind::PlanReady, fin(), "three")).await.unwrap().unwrap();
        assert_eq!(sent(pool.clone()).await, ["one", "three"]);
        // A stop notice takes the latest stop's transition as its key: one
        // per stop.
        assert!(advance_run(&pool, it.id, RunState::Queued, RE::StepFailed, Who::Code, "boom", vec![], None).await.unwrap());
        add_message(&pool, it.id, m(NoticeKind::Blocked, NoticeKey::LatestStop, "stop1")).await.unwrap();
        add_message(&pool, it.id, m(NoticeKind::Blocked, NoticeKey::LatestStop, "stop1-again")).await.unwrap();
        assert!(advance_run(&pool, it.id, RunState::Failed, RE::Retry { stopped_in: RunState::Queued }, Who::Operator, "retry", vec![], None).await.unwrap());
        assert!(advance_run(&pool, it.id, RunState::Queued, RE::StepFailed, Who::Code, "boom", vec![], None).await.unwrap());
        add_message(&pool, it.id, m(NoticeKind::Blocked, NoticeKey::LatestStop, "stop2")).await.unwrap();
        assert_eq!(sent(pool.clone()).await, ["one", "three", "stop1", "stop2"]);
        // The index is what holds it: without it, a repeat goes out.
        sqlx::query("DROP INDEX idx_run_notice").execute(&pool).await.unwrap();
        add_message(&pool, it.id, m(NoticeKind::Finished, fin(), "four")).await.unwrap();
        assert!(sent(pool.clone()).await.contains(&"four".to_string()));
    }

    #[tokio::test]
    async fn comments_are_bound_by_content() {
        let (_d, pool) = temp_db().await;
        let (ev, _, _) = upsert_event(&pool, &issue(4, &["nucleus"], "open")).await.unwrap();
        let it = new_run(&pool, &ev, "labeled:1").await.unwrap();
        assert_eq!(bind_comment(&pool, it.id, "55", "dev", "h1").await.unwrap(), CommentBinding::New);
        assert_eq!(bind_comment(&pool, it.id, "55", "dev", "h1").await.unwrap(), CommentBinding::Same);
        assert_eq!(bind_comment(&pool, it.id, "55", "dev", "h2").await.unwrap(), CommentBinding::Changed);
        assert_eq!(bound_comments(&pool, it.id).await.unwrap(), ["55"]);
    }

    #[tokio::test]
    async fn the_review_stage_is_migrated_away() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        // A database at version 2, as the deployed code left it.
        let pool = crate::db::open(&dir.path().join(super::super::WORK_DB_PATH)).await.unwrap();
        crate::migrate::migrate_steps(
            &pool,
            &[
                crate::migrate::Migration { version: 1, name: "work schema", step: crate::migrate::Step::Sql(SCHEMA_V1) },
                crate::migrate::Migration { version: 2, name: "hidden-content hold", step: crate::migrate::Step::Sql(SCHEMA_V2) },
            ],
        )
        .await
        .unwrap();
        let rows = [
            // (stage, comment_state, failed_stage, comment_op)
            ("review", "proposed", None, None),
            ("review", "approved", None, Some("op1")),
            ("review", "posted", None, None),
            ("review", "skipped", None, None),
            ("failed", "none", Some("review"), None),
            ("blocked", "approved", Some("review"), None),
            ("closed", "posted", None, None),
        ];
        for (n, (stage, cs, failed, op)) in rows.into_iter().enumerate() {
            // One event per run: an event has at most one open run.
            let ev = sqlx::query(
                "INSERT INTO events (source, external_id, kind, title, body, labels_json, state, raw_json, accepted, first_seen_at, last_seen_at)
                 VALUES ('github', ?1, 'issue', 't', 'b', '[]', 'open', '{}', 1, 't', 't')",
            )
            .bind(format!("acme/widget#{n}"))
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid();
            sqlx::query(
                "INSERT INTO items (event_id, repo, title, stage, comment_state, comment_draft, failed_stage, comment_op, created_at, updated_at)
                 VALUES (?5, 'acme/widget', 't', ?1, ?2, 'draft text', ?3, ?4, 't', 't')",
            )
            .bind(stage)
            .bind(cs)
            .bind(failed)
            .bind(op)
            .bind(ev)
            .execute(&pool)
            .await
            .unwrap();
        }
        // The old stages as migration 9 left them; migration 25 moves them on
        // (its own test).
        crate::migrate::migrate_steps(&pool, &MIGRATIONS[..24]).await.unwrap();
        type Row = (String, String, Option<String>, Option<String>, Option<String>);
        let got: Vec<Row> =
            sqlx::query_as("SELECT stage, comment_state, failed_stage, comment_op, closed_at FROM runs ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        let brief: Vec<(&str, &str, Option<&str>, Option<&str>)> =
            got.iter().map(|r| (r.0.as_str(), r.1.as_str(), r.2.as_deref(), r.3.as_deref())).collect();
        assert_eq!(
            brief,
            [
                ("pr", "none", None, None),
                ("pr", "none", None, Some("op1")),
                ("closed", "posted", None, None),
                ("closed", "skipped", None, None),
                ("failed", "none", Some("pr"), None),
                ("blocked", "none", Some("pr"), None),
                ("closed", "posted", None, None),
            ]
        );
        assert!(got[2].4.is_some() && got[3].4.is_some(), "closed rows have closed_at");
        for id in 1..=7 {
            run(&pool, id).await.expect("every migrated row reads as a Run");
        }
        let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('runs')").fetch_all(&pool).await.unwrap();
        assert!(!cols.iter().any(|c| c == "comment_draft"));
        let log: Vec<(i64, String, String)> =
            sqlx::query_as("SELECT run_id, from_stage, to_stage FROM run_transitions ORDER BY run_id").fetch_all(&pool).await.unwrap();
        assert_eq!(
            log,
            [(1, "review".into(), "pr".into()), (2, "review".into(), "pr".into()), (3, "review".into(), "closed".into()), (4, "review".into(), "closed".into())]
        );
    }

    /// Undo migration 17 on `pool` (the run data model): the clone path and
    /// the imported commit go back to `runs`, the new tables and columns are
    /// dropped, and the ledger forgets version 17 (and 19, which adds a
    /// column to the dropped `items`).
    pub(crate) async fn undo_v17(pool: &SqlitePool) {
        let sql = "
            ALTER TABLE runs ADD COLUMN worktree TEXT;
            ALTER TABLE runs ADD COLUMN head_sha TEXT;
            UPDATE runs SET worktree = (SELECT clone_path FROM items i WHERE i.run_id = runs.id AND i.seq = 1),
                            head_sha = (SELECT head_sha FROM items i WHERE i.run_id = runs.id AND i.seq = 1);
            DROP INDEX idx_run_notice;
            ALTER TABLE run_messages DROP COLUMN notice_kind;
            ALTER TABLE run_messages DROP COLUMN notice_key;
            ALTER TABLE plan_versions DROP COLUMN plan_json;
            ALTER TABLE run_tasks DROP COLUMN item_id;
            ALTER TABLE run_tasks DROP COLUMN role;
            DROP TABLE run_reviews;
            DROP TABLE item_transitions;
            DROP TABLE item_deps;
            DROP TABLE items;
            ALTER TABLE runs DROP COLUMN result_mode;
            ALTER TABLE runs DROP COLUMN result_applied;
            ALTER TABLE runs DROP COLUMN forced_reason;
            ALTER TABLE runs DROP COLUMN integration_ref;
            ALTER TABLE runs DROP COLUMN integration_sha;
            ALTER TABLE runs DROP COLUMN tested_sha;
            ALTER TABLE runs DROP COLUMN fix_rounds;
            ALTER TABLE runs DROP COLUMN merged_sha;
            ALTER TABLE runs DROP COLUMN merged_at;
            DELETE FROM schema_migrations WHERE version IN (17, 19)";
        for stmt in sql.split(';') {
            sqlx::query(stmt).execute(pool).await.unwrap();
        }
    }

    /// Undo migration 16 on `pool`: the tables, columns and indexes take
    /// their version-15 names again and the ledger forgets version 16, so a
    /// test can re-run an earlier migration as the code before the rename
    /// did, and the next [`open`] renames again.
    pub(crate) async fn undo_v16(pool: &SqlitePool) {
        let sql = "
            DROP INDEX idx_runs_stage;
            DROP INDEX idx_runs_open_event;
            DROP INDEX idx_runs_gate;
            DROP INDEX idx_run_messages_run;
            ALTER TABLE runs RENAME TO items;
            ALTER TABLE run_messages RENAME TO item_messages;
            ALTER TABLE run_transitions RENAME TO item_transitions;
            ALTER TABLE run_comments RENAME TO item_comments;
            ALTER TABLE run_tasks RENAME TO item_tasks;
            ALTER TABLE item_messages RENAME COLUMN run_id TO item_id;
            ALTER TABLE item_transitions RENAME COLUMN run_id TO item_id;
            ALTER TABLE item_comments RENAME COLUMN run_id TO item_id;
            ALTER TABLE item_tasks RENAME COLUMN run_id TO item_id;
            ALTER TABLE plan_versions RENAME COLUMN run_id TO item_id;
            ALTER TABLE confirmations RENAME COLUMN run_id TO item_id;
            CREATE INDEX idx_items_stage ON items(stage, id);
            CREATE UNIQUE INDEX idx_items_open_event ON items(event_id) WHERE stage NOT IN ('closed','cancelled','stale','merged','not_merged');
            CREATE UNIQUE INDEX idx_items_gate ON items(event_id, gate_event_id) WHERE gate_event_id IS NOT NULL;
            CREATE INDEX idx_item_messages_item ON item_messages(item_id, id);
            DELETE FROM schema_migrations WHERE version = 16";
        for stmt in sql.split(';') {
            sqlx::query(stmt).execute(pool).await.unwrap();
        }
    }

    /// Migration 16 on a database the code before it wrote: a version-15
    /// database built by the real migrations 1 to 15, with rows in every
    /// table the migration renames. Every row and id is kept, reads through
    /// the store, and the constraints and indexes hold under the new names.
    #[tokio::test]
    async fn items_become_runs_with_every_row_and_number_kept() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let pool = crate::db::open(&dir.path().join(super::super::WORK_DB_PATH)).await.unwrap();
        crate::migrate::migrate_steps(&pool, &MIGRATIONS[..15]).await.unwrap();
        let v: i64 = sqlx::query_scalar("SELECT MAX(version) FROM schema_migrations").fetch_one(&pool).await.unwrap();
        assert_eq!(v, 15);
        let fixture = "
            INSERT INTO events (id, source, external_id, project, kind, title, body, labels_json, state, raw_json, accepted, first_seen_at, last_seen_at)
                VALUES (1, 'github', 'acme/widget#1', 'acme/widget', 'issue', 'One', 'b1', '[]', 'open', '{}', 1, 't', 't'),
                       (2, 'github', 'acme/widget#2', 'acme/widget', 'issue', 'Two', 'b2', '[]', 'open', '{}', 1, 't', 't');
            INSERT INTO items (id, event_id, repo, title, stage, plan_draft, plan_version, created_at, updated_at, gate_event_id, hold_hash, last_viewed_at, pushed_at)
                VALUES (7, 1, 'acme/widget', 'One', 'refinement', 'plan two', 2, 't1', 't1', 'labeled:1', NULL, 'v', NULL),
                       (12, 2, 'acme/widget', 'Two', 'in_review', NULL, 0, 't2', 't2', 'labeled:2', 'h', NULL, 'p');
            INSERT INTO item_messages (id, item_id, at, author, via, body, pending_agent, wa_state, notice, plan_version, details, wa_hold)
                VALUES (3, 7, 'a1', 'agent', 'pipeline', 'reply', 0, 'queued', 'n', 2, NULL, NULL),
                       (4, 7, 'a2', 'operator', 'whatsapp', 'ok', 1, NULL, NULL, NULL, 'd', 'viewed:refinement:2');
            INSERT INTO item_transitions (id, item_id, at, from_stage, to_stage, reason)
                VALUES (5, 7, 'x1', NULL, 'queued', 'created'), (6, 12, 'x2', 'pr', 'in_review', 'pr opened');
            INSERT INTO item_comments (item_id, comment_id, author, body_hash, recorded_at) VALUES (7, 'c1', 'maintainer', 'hash1', 'r');
            INSERT INTO item_tasks (item_id, task_id, stage, created_at) VALUES (7, 'task-a', 'eval', 'k1'), (7, 'task-b', 'refinement', 'k2');
            INSERT INTO plan_versions (item_id, version, text, proposed_at) VALUES (7, 1, 'plan one', 'p1'), (7, 2, 'plan two', 'p2');
            INSERT INTO confirmations (id, scope, item_id, decision, plan_version, question, asked_by, state, created_at, expires_at, epoch)
                VALUES (9, 'dm', 7, 'approve_plan', 2, 'Approve?', 'wa:1', 'pending', 'c', '9999', 3),
                       (10, 'dm', NULL, 'allow', NULL, 'Allow?', 'wa:2', 'pending', 'c', '9999', 3);
            INSERT INTO inbound_commands (msg_ref, wa_row_id, item_key, state, received_at, updated_at) VALUES ('m1', 1, '7', 'done', 'r', 'u')";
        for stmt in fixture.split(';') {
            sqlx::query(stmt).execute(&pool).await.unwrap();
        }
        // Version 16 alone: the names (migration 17 adds a new `items`
        // table, the parts of a run).
        crate::migrate::migrate_steps(&pool, &MIGRATIONS[..16]).await.unwrap();

        // Names: the old tables, columns and indexes are gone.
        let names: Vec<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type IN ('table', 'index') AND name NOT LIKE 'sqlite_%' ORDER BY name")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(!names.iter().any(|n| n == "items" || n.starts_with("item_") || n.starts_with("idx_item")), "{names:?}");
        for n in ["runs", "run_messages", "run_transitions", "run_comments", "run_tasks", "idx_runs_stage", "idx_runs_open_event", "idx_runs_gate", "idx_run_messages_run"] {
            assert!(names.iter().any(|x| x == n), "{n} missing: {names:?}");
        }
        for t in ["run_messages", "run_transitions", "run_comments", "run_tasks", "plan_versions", "confirmations"] {
            let cols: Vec<String> = sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{t}')")).fetch_all(&pool).await.unwrap();
            assert!(cols.iter().any(|c| c == "run_id") && !cols.iter().any(|c| c == "item_id"), "{t}: {cols:?}");
            let fk: Vec<(String, String, String)> =
                sqlx::query_as(&format!("SELECT \"table\", \"from\", \"to\" FROM pragma_foreign_key_list('{t}')")).fetch_all(&pool).await.unwrap();
            assert_eq!(fk, [("runs".to_string(), "run_id".to_string(), "id".to_string())], "{t}");
        }
        let broken: Vec<(String, i64)> = sqlx::query_as("SELECT \"table\", rowid FROM pragma_foreign_key_check").fetch_all(&pool).await.unwrap();
        assert!(broken.is_empty(), "{broken:?}");
        pool.close().await;
        let pool = open(dir.path()).await.unwrap();
        assert!(schema_ready(&pool).await);

        // Rows: every number and value kept, read through the store.
        let r7 = run(&pool, 7).await.unwrap();
        // Migration 25 moved it from refinement to planning, its plans kept.
        assert_eq!((r7.event_id, r7.run_state(), r7.plan_version, r7.plan_draft.as_deref()), (1, Some(RunState::Planning), 2, Some("plan two")));
        assert_eq!(r7.tag(), "#7");
        let r12 = run(&pool, 12).await.unwrap();
        assert_eq!((r12.run_state(), r12.hold_hash.as_deref()), (Some(RunState::InReview), Some("h")));
        assert_eq!(list_runs(&pool, false, 10).await.unwrap().iter().map(|r| r.id).collect::<Vec<_>>(), [12, 7]);
        let m = messages(&pool, 7).await.unwrap();
        assert_eq!(m.iter().map(|m| (m.id, m.run_id, m.body.as_str())).collect::<Vec<_>>(), [(3, 7, "reply"), (4, 7, "ok")]);
        assert_eq!((m[0].wa_state.as_deref(), m[0].plan_version, m[1].details.as_deref(), m[1].wa_hold.as_deref()), (Some("queued"), Some(2), Some("d"), Some("viewed:refinement:2")));
        assert_eq!(pending_agent_message(&m), Some(4));
        let log = transitions(&pool, 7).await.unwrap();
        assert_eq!((log[0].id, log[0].run_id, log[0].to_stage.as_str()), (5, 7, "queued"));
        assert_eq!(log.last().unwrap().to_stage, "planning", "migration 25's change is logged after the kept rows");
        assert_eq!(transitions(&pool, 12).await.unwrap()[0].reason, "pr opened");
        assert_eq!(bound_comments(&pool, 7).await.unwrap(), ["c1"]);
        assert_eq!(bind_comment(&pool, 7, "c1", "maintainer", "hash1").await.unwrap(), CommentBinding::Same);
        assert_eq!(run_tasks(&pool, 7).await.unwrap().iter().map(|t| t.task_id.as_str()).collect::<Vec<_>>(), ["task-a", "task-b"]);
        assert_eq!(plan_versions(&pool, 7).await.unwrap().iter().map(|p| (p.version, p.text.as_str())).collect::<Vec<_>>(), [(1, "plan one"), (2, "plan two")]);
        let c = confirmation(&pool, 9).await.unwrap();
        assert_eq!((c.run_id, c.decision.as_str(), c.plan_version), (7, "approve_plan", Some(2)));
        assert!(confirmation(&pool, 10).await.is_err(), "legacy tool approval confirmations are removed");
        assert!(inbound_state(&pool, "m1").await.unwrap().is_some());

        // Constraints under the new names: one open run per event, and the
        // numbering continues after the highest kept id.
        let ev = event(&pool, 1).await.unwrap();
        let new = |gate: &'static str| NewRun { event: &ev, repo: "acme/widget", rev_title: "t", rev_body: "b", gate_event_id: gate, label_event_id: None, gate_actor: "a", gate_at: "t" };
        assert!(create_run(&pool, &new("labeled:9")).await.unwrap().is_none(), "run 7 is still open for event 1");
        sqlx::query("UPDATE runs SET stage = 'cancelled' WHERE id = 7").execute(&pool).await.unwrap();
        let next = create_run(&pool, &new("labeled:9")).await.unwrap().expect("a new run once the old one ended");
        assert_eq!(next.id, 13);
        assert!(advance_run(&pool, next.id, RunState::Queued, crate::work::run_state::RunEvent::Cancel, crate::work::run_state::Who::Operator, "test", vec![], None).await.unwrap());
        assert_eq!(transitions(&pool, 13).await.unwrap().last().unwrap().to_stage, "cancelled");
    }

    /// A database at version 4, as the deployed code left it.
    pub(crate) async fn db_at_v4(dir: &Path) -> SqlitePool {
        std::fs::create_dir_all(dir.join("memory")).unwrap();
        let pool = crate::db::open(&dir.join(super::super::WORK_DB_PATH)).await.unwrap();
        crate::migrate::migrate_steps(
            &pool,
            &[
                crate::migrate::Migration { version: 1, name: "work schema", step: crate::migrate::Step::Sql(SCHEMA_V1) },
                crate::migrate::Migration { version: 2, name: "hidden-content hold", step: crate::migrate::Step::Sql(SCHEMA_V2) },
                crate::migrate::Migration { version: 3, name: "no comment approval", step: crate::migrate::Step::Sql(SCHEMA_V3) },
                crate::migrate::Migration { version: 4, name: "operator confirmations", step: crate::migrate::Step::Sql(SCHEMA_V4) },
            ],
        )
        .await
        .unwrap();
        pool
    }

    #[tokio::test]
    async fn the_group_surfaces_are_migrated_to_the_dm() {
        let dir = tempfile::tempdir().unwrap();
        let pool = db_at_v4(dir.path()).await;
        // (surface, group_jid, stage): a cancelled run whose thread ran in a
        // group, one waiting for its group, one in the DM, one not on
        // WhatsApp yet.
        let rows = [("group", Some("g1"), "cancelled"), ("pending", None, "refinement"), ("dm", None, "refinement"), ("none", None, "eval")];
        for (n, (surface, jid, stage)) in rows.into_iter().enumerate() {
            let ev = sqlx::query(
                "INSERT INTO events (source, external_id, kind, title, body, labels_json, state, raw_json, accepted, first_seen_at, last_seen_at)
                 VALUES ('github', ?1, 'issue', 't', 'b', '[]', 'open', '{}', 1, 't', 't')",
            )
            .bind(format!("acme/widget#{n}"))
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid();
            sqlx::query(
                "INSERT INTO items (event_id, repo, title, stage, surface, group_jid, group_requested_at, created_at, updated_at)
                 VALUES (?1, 'acme/widget', 't', ?2, ?3, ?4, CASE WHEN ?3 IN ('group', 'pending') THEN 't' END, 't', 't')",
            )
            .bind(ev)
            .bind(stage)
            .bind(surface)
            .bind(jid)
            .execute(&pool)
            .await
            .unwrap();
        }
        for (scope, state) in [("group:1", "pending"), ("dm", "pending"), ("group:2", "declined")] {
            sqlx::query(
                "INSERT INTO confirmations (scope, item_id, decision, question, asked_by, state, created_at, expires_at)
                 VALUES (?1, 2, 'cancel', 'q', 'wa:x', ?2, 't', '9999')",
            )
            .bind(scope)
            .bind(state)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool.close().await;
        let pool = open(dir.path()).await.unwrap();
        assert!(schema_ready(&pool).await);
        let surfaces: Vec<String> = sqlx::query_scalar("SELECT surface FROM runs ORDER BY id").fetch_all(&pool).await.unwrap();
        assert_eq!(surfaces, ["dm", "dm", "dm", "none"]);
        let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('runs')").fetch_all(&pool).await.unwrap();
        assert!(!cols.iter().any(|c| c.starts_with("group_")), "{cols:?}");
        let states: Vec<String> = sqlx::query_scalar("SELECT state FROM confirmations ORDER BY id").fetch_all(&pool).await.unwrap();
        assert_eq!(states, ["replaced", "pending", "declined"], "an open question in a group scope is closed");
        for id in 1..=4 {
            run(&pool, id).await.expect("every migrated row reads as a Run");
        }
    }

    #[tokio::test]
    async fn the_migrations_keep_every_known_plan_and_move_a_group_run_to_the_dm() {
        let dir = tempfile::tempdir().unwrap();
        let pool = db_at_v4(dir.path()).await;
        let ev = |n: i64| {
            let pool = pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO events (source, external_id, kind, title, body, labels_json, state, raw_json, accepted, first_seen_at, last_seen_at)
                     VALUES ('github', ?1, 'issue', 't', 'b', '[]', 'open', '{}', 1, 't', 't')",
                )
                .bind(format!("acme/widget#{n}"))
                .execute(&pool)
                .await
                .unwrap()
                .last_insert_rowid()
            }
        };
        // Run 1: in refinement in a group, plan v2 proposed; its thread holds
        // the replies that carried v1 and v2, and an unsent message.
        let e1 = ev(1).await;
        sqlx::query(
            "INSERT INTO items (event_id, repo, title, stage, surface, group_jid, plan_draft, plan_version, created_at, updated_at)
             VALUES (?1, 'acme/widget', 't', 'refinement', 'group', 'g1', 'the whole plan v2', 2, 't', '2026-09-25T10:00:00.000Z')",
        )
        .bind(e1)
        .execute(&pool)
        .await
        .unwrap();
        for (at, body, wa) in [
            ("2026-09-24T10:00:00.000Z", "Idea.\n── plan v1 ──\nthe whole plan v1\n── end of plan v1 ──\nOK?", Some("queued")),
            ("2026-09-24T11:00:00.000Z", "Better.\n── plan v2 ──\nthe whole plan v2\n── end of plan v2 ──", None),
        ] {
            sqlx::query("INSERT INTO item_messages (item_id, at, author, via, body, wa_state) VALUES (1, ?1, 'agent', 'pipeline', ?2, ?3)")
                .bind(at)
                .bind(body)
                .bind(wa)
                .execute(&pool)
                .await
                .unwrap();
        }
        // Run 2: cancelled after its plan v1 was approved; no reply is left
        // to recover it from.
        let e2 = ev(2).await;
        sqlx::query(
            "INSERT INTO items (event_id, repo, title, stage, surface, plan_draft, plan_version, approved_plan, approved_version,
                                approved_at, created_at, updated_at)
             VALUES (?1, 'acme/widget', 't', 'cancelled', 'dm', 'approved text', 1, 'approved text', 1, '2026-09-23T09:00:00.000Z', 't', 't')",
        )
        .bind(e2)
        .execute(&pool)
        .await
        .unwrap();
        // Up to migration 24: the plan step's names; migration 25 moves the
        // stages on (its own test).
        crate::migrate::migrate_steps(&pool, &MIGRATIONS[..24]).await.unwrap();
        let it = run(&pool, 1).await.unwrap();
        assert_eq!((it.surface.as_str(), it.plan_refused_chars, it.plan_refusals), ("dm", None, 0));
        let v1 = plan_versions(&pool, 1).await.unwrap();
        assert_eq!(
            v1,
            [
                PlanVersion { version: 1, text: "the whole plan v1".into(), at: "2026-09-24T10:00:00.000Z".into() },
                PlanVersion { version: 2, text: "the whole plan v2".into(), at: "2026-09-24T11:00:00.000Z".into() },
            ]
        );
        let msgs = messages(&pool, 1).await.unwrap();
        assert_eq!(msgs.iter().map(|m| m.plan_version).collect::<Vec<_>>(), [Some(1), Some(2)]);
        assert_eq!(msgs[1].wa_state.as_deref(), Some("none"), "an unsent message is not sent in full after the change");
        let v2 = plan_versions(&pool, 2).await.unwrap();
        assert_eq!(v2, [PlanVersion { version: 1, text: "approved text".into(), at: "2026-09-23T09:00:00.000Z".into() }]);
        // Running the plan step again (on the names it was written for)
        // changes nothing.
        undo_v17(&pool).await;
        undo_v16(&pool).await;
        schema_v7(&pool).await.unwrap();
        crate::migrate::migrate_steps(&pool, &MIGRATIONS[..24]).await.unwrap();
        assert_eq!(plan_versions(&pool, 1).await.unwrap(), v1);
    }

    #[test]
    fn the_legacy_database_is_renamed_once() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        rusqlite::Connection::open(ws.join(LEGACY_DB_PATH)).unwrap()
            .execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)").unwrap();
        let main = std::fs::read(ws.join(LEGACY_DB_PATH)).unwrap();
        adopt_legacy_db(ws).unwrap();
        assert!(!ws.join(LEGACY_DB_PATH).exists());
        assert_eq!(std::fs::read(ws.join(super::super::WORK_DB_PATH)).unwrap(), main);
        // With both names present, nothing is moved: work.db wins.
        std::fs::write(ws.join(LEGACY_DB_PATH), "old").unwrap();
        adopt_legacy_db(ws).unwrap();
        assert_eq!(std::fs::read_to_string(ws.join(LEGACY_DB_PATH)).unwrap(), "old");
        assert_eq!(std::fs::read(ws.join(super::super::WORK_DB_PATH)).unwrap(), main);
    }

    #[tokio::test]
    async fn opening_a_legacy_database_keeps_its_rows_and_moves_the_poll_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        // A database written under the old name, with a poll cursor.
        {
            let raw = crate::db::open(&ws.join(LEGACY_DB_PATH)).await.unwrap();
            sqlx::query("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)").execute(&raw).await.unwrap();
            sqlx::query("INSERT INTO meta (key, value) VALUES ('lastpoll:intake:github:acme/widget', '42')").execute(&raw).await.unwrap();
            raw.close().await;
        }
        let pool = open(ws).await.unwrap();
        assert!(!ws.join(LEGACY_DB_PATH).exists());
        assert_eq!(meta(&pool, "lastpoll:work:github:acme/widget").await.unwrap().as_deref(), Some("42"));
        assert_eq!(meta(&pool, "lastpoll:intake:github:acme/widget").await.unwrap(), None);
    }

    #[test]
    fn an_interrupted_rename_is_finished_without_losing_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        // The log already moved; the main file did not.
        std::fs::write(ws.join(LEGACY_DB_PATH), b"main").unwrap();
        std::fs::write(ws.join("memory/work.db-wal"), b"log").unwrap();
        adopt_legacy_db(ws).unwrap();
        assert_eq!(std::fs::read(ws.join(super::super::WORK_DB_PATH)).unwrap(), b"main");
        assert_eq!(std::fs::read(ws.join("memory/work.db-wal")).unwrap(), b"log");
    }

    #[test]
    fn a_note_is_one_short_line_and_its_details() {
        assert_eq!(split_note("✅ Plan v2 approved."), ("✅ Plan v2 approved.".into(), None));
        assert_eq!(
            split_note("📬 Draft PR #11 opened · tests passed\nhttps://example.invalid/pull/11\n\nThe summary."),
            ("📬 Draft PR #11 opened · tests passed".into(), Some("https://example.invalid/pull/11\n\nThe summary.".into()))
        );
        let long = format!("⚠️ Item #1 failed: {}", "error text ".repeat(40));
        let (line, details) = split_note(&long);
        assert!(line.chars().count() <= NOTE_LINE_CHARS + 1 && line.ends_with('…'), "{line}");
        assert!(details.unwrap().ends_with("error text"), "the cut part is kept");
    }

    #[tokio::test]
    async fn notes_are_stored_as_a_line_and_details_other_messages_whole() {
        let (_d, pool) = temp_db().await;
        let e = issue(1, &["nucleus"], "open");
        let (ev, _, _) = upsert_event(&pool, &e).await.unwrap();
        let run = create_run(
            &pool,
            &NewRun { event: &ev, repo: "acme/widget", rev_title: "t", rev_body: "b", gate_event_id: "g", label_event_id: None, gate_actor: "a", gate_at: "t" },
        )
        .await
        .unwrap()
        .unwrap();
        for (author, body) in [("nucleus", "Line one\nmore"), ("agent", "Line one\nmore")] {
            add_message(&pool, run.id, NewMessage { author, via: "pipeline", body, external_ref: None, pending_agent: false, notice: None })
                .await
                .unwrap();
        }
        let m = messages(&pool, run.id).await.unwrap();
        assert_eq!((m[0].body.as_str(), m[0].details.as_deref()), ("Line one", Some("more")));
        assert_eq!((m[1].body.as_str(), m[1].details.as_deref()), ("Line one\nmore", None));
    }

    #[tokio::test]
    async fn collaborator_cache_expires() {
        let (_d, pool) = temp_db().await;
        assert_eq!(cached_collaborator(&pool, "acme/widget", "Dev", 60).await.unwrap(), None);
        cache_collaborator(&pool, "Acme/Widget", "dev", true).await.unwrap();
        assert_eq!(cached_collaborator(&pool, "acme/widget", "DEV", 60).await.unwrap(), Some(true));
        assert_eq!(cached_collaborator(&pool, "acme/widget", "dev", 0).await.unwrap(), None);
    }
}

// ── The send gate's wait (ADR-049 package S3) ───────────────────────────

fn gate_wait_key(run_id: i64) -> String {
    format!("gatewait:{run_id}")
}

/// Record that run `run_id`'s step waits at the send gate (the refusal's
/// code-owned words); the first time with the time now.
pub async fn set_gate_wait(pool: &SqlitePool, run_id: i64, text: &str) -> Result<()> {
    let v = serde_json::json!({ "text": text, "since": crate::timestamp::now() }).to_string();
    sqlx::query("INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = json_set(meta.value, '$.text', ?3)")
        .bind(gate_wait_key(run_id))
        .bind(v)
        .bind(text)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn clear_gate_wait(pool: &SqlitePool, run_id: i64) -> Result<()> {
    sqlx::query("DELETE FROM meta WHERE key = ?1").bind(gate_wait_key(run_id)).execute(pool).await?;
    Ok(())
}

/// Run `run_id`'s send-gate wait: (text, since).
pub async fn gate_wait(pool: &SqlitePool, run_id: i64) -> Result<Option<(String, String)>> {
    let Some(v) = meta(pool, &gate_wait_key(run_id)).await? else { return Ok(None) };
    let v: serde_json::Value = serde_json::from_str(&v)?;
    Ok(Some((v["text"].as_str().unwrap_or_default().to_string(), v["since"].as_str().unwrap_or_default().to_string())))
}

// ── The usage guard's wait (ADR-049 §4.3, C5) ───────────────────────────

/// The `meta` key of run `run_id`'s usage wait: one row per run, whatever
/// the number of its sessions held, so the needs-you list has one line per
/// run and not one per tick or per item.
fn usage_wait_key(run_id: i64) -> String {
    format!("usagewait:{run_id}")
}

/// A run whose next session waits for the usage guard.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageWait {
    pub run_id: i64,
    /// The guard's code-owned words ([`crate::usage::guard::Verdict::text`]).
    pub text: String,
    /// When the run started waiting (kept while it keeps waiting).
    pub since: String,
    /// With no reading after a usage probe: the probe's cause code
    /// (`usage::guard::ProbeCause::as_str`).
    pub cause: Option<String>,
}

/// Record that a session of `run_id` waits for the guard: the first time
/// with the time now, later only the text changes.
pub async fn set_usage_wait(pool: &SqlitePool, run_id: i64, text: &str, cause: Option<&str>) -> Result<()> {
    let v = serde_json::json!({ "text": text, "since": crate::timestamp::now(), "cause": cause }).to_string();
    sqlx::query(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = json_set(json_set(meta.value, '$.text', ?3), '$.cause', ?4)",
    )
    .bind(usage_wait_key(run_id))
    .bind(v)
    .bind(text)
    .bind(cause)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn clear_usage_wait(pool: &SqlitePool, run_id: i64) -> Result<()> {
    sqlx::query("DELETE FROM meta WHERE key = ?1").bind(usage_wait_key(run_id)).execute(pool).await?;
    Ok(())
}

fn parse_usage_wait(run_id: i64, value: &str) -> Option<UsageWait> {
    let v: serde_json::Value = serde_json::from_str(value).ok()?;
    Some(UsageWait {
        run_id,
        text: v.get("text")?.as_str()?.to_string(),
        since: v.get("since")?.as_str()?.to_string(),
        cause: v.get("cause").and_then(|c| c.as_str()).map(str::to_string),
    })
}

/// Run `run_id`'s usage wait, when it waits.
pub async fn usage_wait(pool: &SqlitePool, run_id: i64) -> Result<Option<UsageWait>> {
    Ok(meta(pool, &usage_wait_key(run_id)).await?.and_then(|v| parse_usage_wait(run_id, &v)))
}

/// The usage waits of runs that are not finished, oldest first.
pub async fn usage_waits(pool: &SqlitePool) -> Result<Vec<UsageWait>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT m.key, m.value FROM meta m JOIN runs r ON m.key = 'usagewait:' || r.id
          WHERE m.key LIKE 'usagewait:%' AND r.stage IN ('planning', 'building', 'reviewing')",
    )
    .fetch_all(pool)
    .await?;
    let mut out: Vec<UsageWait> = rows
        .into_iter()
        .filter_map(|(k, v)| parse_usage_wait(k.strip_prefix("usagewait:")?.parse().ok()?, &v))
        .collect();
    out.sort_by(|a, b| a.since.cmp(&b.since));
    Ok(out)
}

/// Whether run `run_id` has had a lead session chosen (a first lead turn
/// was dispatched).
pub async fn has_lead_choice(pool: &SqlitePool, run_id: i64) -> Result<bool> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM level_choices WHERE run_id = ?1 AND role = 'lead'").bind(run_id).fetch_one(pool).await?;
    Ok(n > 0)
}

/// ADR-049 S10: apply a returning node's change record to work.db in one
/// transaction: an event of the returning node is added unless the primary
/// has one with the same source and id (the store's own deduplication).
pub fn swarm_final_state(table: &str, row: &serde_json::Map<String,serde_json::Value>) -> bool {
    match table {
        "runs" => row.get("stage").and_then(|v|v.as_str()).and_then(crate::work::run_state::RunState::parse).is_some_and(crate::work::run_state::RunState::is_terminal),
        _ => false,
    }
}

pub async fn apply_change(workspace_root: &Path, rec: &crate::swarm::changes::ChangeRecord, rule: crate::swarm::rules::Rule) -> std::result::Result<crate::swarm::changes::Applied, String> {
    // ADR-049 S11: a decision of the agent or the operator about a run's
    // rows is applied exactly (the store's CHECK constraints apply).
    if rule == crate::swarm::rules::Rule::Exact {
        let pool = open(workspace_root).await.map_err(|e| format!("{e:#}"))?;
        let r = crate::swarm::changes::apply_with(&pool, rec, rule, &|_| Ok(())).await;
        pool.close().await;
        return r;
    }
    if rec.table != "events" {
        return Err(format!("work.db:{} takes no records", rec.table));
    }
    let pool = open(workspace_root).await.map_err(|e| format!("{e:#}"))?;
    // Keep the integer key and origin. The common applier deduplicates by
    // this natural key and records/returns the actual integer key it matched.
    let rule = crate::swarm::rules::Rule::KeptBy(&["source", "external_id"]);
    let r = crate::swarm::changes::apply_with(&pool, rec, rule, &|row| {
        if row.get("source").and_then(|v| v.as_str()).is_none_or(|s| s.is_empty()) {
            return Err("an event names no source".into());
        }
        Ok(())
    })
    .await;
    pool.close().await;
    r
}
