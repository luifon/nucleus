//! Skill suggestions and the transcript-review ledger (ADR-038).
//!
//! Core owns `memory/skill_learner.db` (ADR-020 DB-ownership). Every write
//! goes through this module; its writers are invocations of the one
//! `nucleus` binary: the skill-gap learner's sweep and backfill, the
//! `nucleus skills` operator commands, and the dashboard. Each state change
//! of a suggestion is one `BEGIN IMMEDIATE` transaction whose `WHERE` clause
//! re-checks the status it changes, so two invocations never both decide
//! the same suggestion.
//!
//! Tables:
//!
//! - `suggestions` — a proposed new skill (`create`) or a change to an
//!   existing personal skill (`patch`, stored as the full SKILL.md that
//!   results; the reviewer writes it as edits, [`skill_text`]), waiting for
//!   the operator ([`suggestions`]).
//! - `suggestion_evidence` — the sessions a suggestion came from, with short
//!   quotes.
//! - `reviewed_sessions` — per session, how far the learner has read it, so
//!   a session that continued later is reviewed only for its new part
//!   ([`ledger`]).
//! - `review_runs` — one row per review session the learner ran: a part of
//!   a session, a candidate promotion, the diary gap pass, the curator.
//! - `candidates`, `candidate_evidence` — candidate workflows: work the
//!   reviews saw repeated, with the session parts and local dates it was
//!   seen on, until code promotes it to a suggestion ([`candidates`]).
//! - `store_meta` — the store's random id ([`store_id`]) and the time the
//!   record of skill use started ([`uses::SINCE_KEY`]).
//! - `skill_uses`, `skill_use_unknown` — the record of skill use: one row per
//!   use of a skill of the two skill trees, and a per-day count of names that
//!   are not such a skill ([`uses`], ADR-049 §4.4).
//!
//! Losing this file loses the pending suggestions and makes the next sweep
//! review every session again. It is not rebuilt from anything.

pub mod apply;
pub mod auto;
pub mod auto_edit;
pub mod candidates;
pub mod filing;
pub mod knowledge;
pub mod line_check;
pub mod ledger;
pub mod provenance;
pub mod skill_text;
pub mod suggestions;
pub mod uses;

use anyhow::Result;
use sqlx::SqlitePool;
use std::path::Path;

pub const DB_PATH: &str = "memory/skill_learner.db";

pub const MIGRATIONS: &[crate::migrate::Migration] = &[crate::migrate::Migration {
    version: 1,
    name: "adr038-skill-suggestions",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE IF NOT EXISTS suggestions (
            id                 INTEGER PRIMARY KEY AUTOINCREMENT,
            kind               TEXT NOT NULL CHECK (kind IN ('create','patch')),
            name               TEXT NOT NULL,
            draft              TEXT NOT NULL,
            rationale          TEXT NOT NULL,
            base_hash          TEXT,
            origin             TEXT NOT NULL CHECK (origin IN ('live','backfill','manual')),
            status             TEXT NOT NULL DEFAULT 'pending'
                               CHECK (status IN ('pending','accepted','rejected','superseded')),
            reject_reason      TEXT,
            superseded_by      INTEGER REFERENCES suggestions(id),
            overrides_rejected INTEGER REFERENCES suggestions(id),
            why_new            TEXT,
            edited             INTEGER NOT NULL DEFAULT 0,
            created_at         TEXT NOT NULL,
            updated_at         TEXT NOT NULL,
            decided_at         TEXT
        );
        CREATE INDEX IF NOT EXISTS suggestions_status_name ON suggestions(status, name);
        CREATE TABLE IF NOT EXISTS suggestion_evidence (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            suggestion_id INTEGER NOT NULL REFERENCES suggestions(id),
            session_id    TEXT,
            source        TEXT NOT NULL CHECK (source IN ('transcript','index','manual')),
            agent         TEXT,
            note          TEXT NOT NULL DEFAULT '',
            quotes        TEXT NOT NULL DEFAULT '[]',
            created_at    TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS suggestion_evidence_suggestion ON suggestion_evidence(suggestion_id);
        CREATE TABLE IF NOT EXISTS reviewed_sessions (
            session_id TEXT PRIMARY KEY,
            source     TEXT NOT NULL CHECK (source IN ('transcript','index')),
            agent      TEXT,
            position   INTEGER NOT NULL,
            file_size  INTEGER,
            outcome    TEXT NOT NULL,
            reviews    INTEGER NOT NULL DEFAULT 0,
            failures   INTEGER NOT NULL DEFAULT 0,
            signals    TEXT,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS review_runs (
            id                INTEGER PRIMARY KEY AUTOINCREMENT,
            pass              TEXT NOT NULL CHECK (pass IN ('live','backfill')),
            session_id        TEXT NOT NULL,
            source            TEXT NOT NULL CHECK (source IN ('transcript','index')),
            from_pos          INTEGER NOT NULL,
            to_pos            INTEGER NOT NULL,
            review_session_id TEXT,
            outcome           TEXT NOT NULL,
            created           INTEGER NOT NULL DEFAULT 0,
            evidence_added    INTEGER NOT NULL DEFAULT 0,
            detail            TEXT,
            started_at        TEXT NOT NULL,
            finished_at       TEXT
        )",
    ),
},
// The transcript's first line (hash), so a rewritten file is read again
// from the start; and the number of text turns read, so a transcript
// Claude Code deletes part-way is continued from the session index.
crate::migrate::Migration {
    version: 2,
    name: "adr038-ledger-head-and-text-turns",
    step: crate::migrate::Step::Sql(
        "ALTER TABLE reviewed_sessions ADD COLUMN head_hash TEXT;
        ALTER TABLE reviewed_sessions ADD COLUMN text_turns INTEGER",
    ),
},
// A random id of this store, made once when the database is created (or
// migrated). Suggestion ids restart in a new store; the WhatsApp notice's
// dedup key carries this id so a new store's notices are not taken for an
// old store's.
crate::migrate::Migration {
    version: 3,
    name: "adr038-store-id",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE IF NOT EXISTS store_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        INSERT OR IGNORE INTO store_meta (key, value) VALUES ('store_id', lower(hex(randomblob(16))))",
    ),
},
// Every model pass files suggestions (no pass writes skills): new origins
// (`candidate`, `gap`, `curator`), new evidence sources (`diary`,
// `library`), the skills a curator consolidation retires, and review-run
// rows for the passes that read no session part. SQLite cannot change a
// CHECK constraint in place, so the three tables are rebuilt.
crate::migrate::Migration {
    version: 4,
    name: "skill-learner-origins-retires-runs",
    step: crate::migrate::Step::Rust(rebuild_v4),
},
// Candidate workflows: repeated work recorded across days until code
// promotes it to a suggestion (see `candidates`).
crate::migrate::Migration {
    version: 5,
    name: "skill-learner-candidates",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE IF NOT EXISTS candidates (
            id               INTEGER PRIMARY KEY AUTOINCREMENT,
            name             TEXT NOT NULL,
            description      TEXT NOT NULL,
            skill            TEXT,
            status           TEXT NOT NULL DEFAULT 'open'
                             CHECK (status IN ('open','promoted','expired','failed')),
            suggestion_id    INTEGER REFERENCES suggestions(id),
            failures         INTEGER NOT NULL DEFAULT 0,
            detail           TEXT,
            created_at       TEXT NOT NULL,
            updated_at       TEXT NOT NULL,
            last_evidence_at TEXT NOT NULL,
            closed_at        TEXT
        );
        CREATE UNIQUE INDEX IF NOT EXISTS candidates_open_name ON candidates(name) WHERE status = 'open';
        CREATE TABLE IF NOT EXISTS candidate_evidence (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            candidate_id INTEGER NOT NULL REFERENCES candidates(id),
            session_id   TEXT NOT NULL,
            source       TEXT NOT NULL CHECK (source IN ('transcript','index')),
            agent        TEXT,
            from_pos     INTEGER NOT NULL,
            to_pos       INTEGER NOT NULL,
            local_date   TEXT NOT NULL,
            note         TEXT NOT NULL DEFAULT '',
            created_at   TEXT NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS candidate_evidence_part
            ON candidate_evidence(candidate_id, session_id, from_pos, to_pos)",
    ),
},
// ADR-042 §4: knowledge suggestions for agent profiles, with the same
// lifecycle as skill suggestions, and the record of each knowledge review
// (first draft, size review, learning from the work log).
crate::migrate::Migration {
    version: 6,
    name: "adr042-knowledge-suggestions",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE IF NOT EXISTS knowledge_suggestions (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            profile       TEXT NOT NULL,
            kind          TEXT NOT NULL CHECK (kind IN ('first','change','prune')),
            draft         TEXT NOT NULL,
            rationale     TEXT NOT NULL,
            base_hash     TEXT NOT NULL,
            origin        TEXT NOT NULL
                          CHECK (origin IN ('manual','session','worklog','learner','first-draft','size-review')),
            status        TEXT NOT NULL DEFAULT 'pending'
                          CHECK (status IN ('pending','accepted','rejected','superseded')),
            reject_reason TEXT,
            superseded_by INTEGER REFERENCES knowledge_suggestions(id),
            edited        INTEGER NOT NULL DEFAULT 0,
            decided_by    TEXT CHECK (decided_by IN ('operator','auto')),
            created_at    TEXT NOT NULL,
            updated_at    TEXT NOT NULL,
            decided_at    TEXT
        );
        CREATE UNIQUE INDEX IF NOT EXISTS knowledge_one_pending ON knowledge_suggestions(profile) WHERE status = 'pending';
        CREATE TABLE IF NOT EXISTS knowledge_evidence (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            suggestion_id INTEGER NOT NULL REFERENCES knowledge_suggestions(id),
            source        TEXT NOT NULL CHECK (source IN ('worklog','transcript','repository','manual','size-check')),
            ref           TEXT,
            note          TEXT NOT NULL DEFAULT '',
            quotes        TEXT NOT NULL DEFAULT '[]',
            created_at    TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS knowledge_evidence_suggestion ON knowledge_evidence(suggestion_id);
        CREATE TABLE IF NOT EXISTS knowledge_reviews (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            profile    TEXT NOT NULL,
            pass       TEXT NOT NULL CHECK (pass IN ('first-draft','size-review','worklog')),
            outcome    TEXT NOT NULL,
            suggestion_id INTEGER,
            cursor     TEXT,
            detail     TEXT,
            started_at TEXT NOT NULL,
            finished_at TEXT
        );
        CREATE INDEX IF NOT EXISTS knowledge_reviews_profile ON knowledge_reviews(profile, pass)",
    ),
},
// ADR-042 §6: automatic mode per target (a skill or a profile's knowledge)
// and the record of every automatic edit, with the text it replaced so a
// revert can restore it.
crate::migrate::Migration {
    version: 7,
    name: "adr042-automatic-edits",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE IF NOT EXISTS auto_targets (
            target_kind TEXT NOT NULL CHECK (target_kind IN ('skill','knowledge')),
            name        TEXT NOT NULL,
            mode        TEXT NOT NULL DEFAULT 'off' CHECK (mode IN ('off','proposed','on')),
            streak      INTEGER NOT NULL DEFAULT 0,
            updated_at  TEXT NOT NULL,
            PRIMARY KEY (target_kind, name)
        );
        CREATE TABLE IF NOT EXISTS auto_edits (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            target_kind   TEXT NOT NULL CHECK (target_kind IN ('skill','knowledge')),
            name          TEXT NOT NULL,
            suggestion_id INTEGER NOT NULL,
            path          TEXT NOT NULL,
            previous_text TEXT,
            new_text      TEXT NOT NULL,
            commit_sha    TEXT,
            reviewer      TEXT NOT NULL,
            review_json   TEXT NOT NULL,
            local_day     TEXT NOT NULL,
            applied_at    TEXT NOT NULL,
            reverted_at   TEXT,
            revert_commit TEXT,
            digest_sent_at TEXT
        );
        CREATE INDEX IF NOT EXISTS auto_edits_target_day ON auto_edits(target_kind, name, local_day);
        CREATE TABLE IF NOT EXISTS auto_reviews (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            target_kind   TEXT NOT NULL CHECK (target_kind IN ('skill','knowledge')),
            suggestion_id INTEGER NOT NULL,
            reviewer      TEXT NOT NULL,
            verdict       TEXT NOT NULL,
            outcome       TEXT NOT NULL,
            detail        TEXT,
            created_at    TEXT NOT NULL
        )",
    ),
},
// ADR-042 §8: the monthly track-record review, one item per agent per
// month with code's recommendation and the numbers it used, until the
// operator decides it.
crate::migrate::Migration {
    version: 8,
    name: "adr042-agent-review-items",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE IF NOT EXISTS agent_review_items (
            id             INTEGER PRIMARY KEY AUTOINCREMENT,
            month          TEXT NOT NULL,
            profile        TEXT NOT NULL,
            kind           TEXT NOT NULL,
            recommendation TEXT NOT NULL CHECK (recommendation IN ('keep','split','merge','retire')),
            reasons        TEXT NOT NULL DEFAULT '[]',
            numbers        TEXT NOT NULL,
            status         TEXT NOT NULL DEFAULT 'pending'
                           CHECK (status IN ('pending','kept','split','merged','retired','dismissed')),
            decided_at     TEXT,
            detail         TEXT,
            created_at     TEXT NOT NULL,
            UNIQUE (month, profile)
        )",
    ),
},
// ADR-042 review fixes: the work log as code-owned rows (the
// `worklog.jsonl` file is a mirror for the `.nucleus` history, never read
// back); the SHA-256 of every file code wrote or the operator approved, so
// a reader can tell a file changed outside Nucleus; a generation per
// automatic-mode target, so a mode change stops an attempt in flight.
crate::migrate::Migration {
    version: 9,
    name: "adr042-review-fixes",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE IF NOT EXISTS work_log (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            profile    TEXT NOT NULL,
            repo       TEXT NOT NULL,
            key        TEXT NOT NULL,
            entry      TEXT NOT NULL,
            created_at TEXT NOT NULL,
            UNIQUE (profile, key)
        );
        CREATE TABLE IF NOT EXISTS trusted_files (
            path        TEXT PRIMARY KEY,
            sha256      TEXT NOT NULL,
            recorded_by TEXT NOT NULL,
            recorded_at TEXT NOT NULL
        );
        ALTER TABLE auto_targets ADD COLUMN generation INTEGER NOT NULL DEFAULT 0",
    ),
},
// ADR-042 open parts: what each engineer last wrote into its repository
// (§3.4), how far the learner read each of the operator's sessions in a
// profile's repository or area folder (§3.8.2), the operator's corrections
// it found there (§8), and the `sessions` pass of the knowledge reviews
// (the table is rebuilt for its CHECK constraint; nothing references it).
crate::migrate::Migration {
    version: 10,
    name: "adr042-output-sessions-corrections",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE IF NOT EXISTS repo_outputs (
            profile        TEXT PRIMARY KEY,
            output         TEXT NOT NULL CHECK (output IN ('draft-pr','local')),
            knowledge_hash TEXT,
            target         TEXT,
            branch         TEXT,
            pushed_sha     TEXT,
            pr_url         TEXT,
            outcome        TEXT NOT NULL,
            detail         TEXT,
            updated_at     TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS profile_sessions (
            session_id TEXT PRIMARY KEY,
            profile    TEXT NOT NULL,
            lines      INTEGER NOT NULL,
            file_size  INTEGER,
            outcome    TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS agent_corrections (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            profile    TEXT NOT NULL,
            session_id TEXT NOT NULL,
            quote      TEXT NOT NULL,
            created_at TEXT NOT NULL,
            UNIQUE (profile, session_id, quote)
        );
        CREATE TABLE knowledge_reviews_v10 (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            profile    TEXT NOT NULL,
            pass       TEXT NOT NULL CHECK (pass IN ('first-draft','size-review','worklog','sessions')),
            outcome    TEXT NOT NULL,
            suggestion_id INTEGER,
            cursor     TEXT,
            detail     TEXT,
            started_at TEXT NOT NULL,
            finished_at TEXT
        );
        INSERT INTO knowledge_reviews_v10 (id, profile, pass, outcome, suggestion_id, cursor, detail, started_at, finished_at)
            SELECT id, profile, pass, outcome, suggestion_id, cursor, detail, started_at, finished_at FROM knowledge_reviews;
        DROP TABLE knowledge_reviews;
        ALTER TABLE knowledge_reviews_v10 RENAME TO knowledge_reviews;
        CREATE INDEX IF NOT EXISTS knowledge_reviews_profile ON knowledge_reviews(profile, pass)",
    ),
},
// ADR-042 review fixes (H1, M4): the ADR-040 request a draft-pr
// publication waits on, and where each accepted knowledge change was
// learned (so content learned for one repository is never published to
// another).
crate::migrate::Migration {
    version: 11,
    name: "adr042-publication-approvals-sources",
    step: crate::migrate::Step::Sql(
        "ALTER TABLE repo_outputs ADD COLUMN approval_request INTEGER;
        CREATE TABLE IF NOT EXISTS knowledge_sources (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            profile       TEXT NOT NULL,
            suggestion_id INTEGER NOT NULL,
            source        TEXT NOT NULL,
            reference     TEXT,
            repository    TEXT,
            recorded_at   TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS knowledge_sources_profile ON knowledge_sources(profile)",
    ),
},
// ADR-049 §4.4: the record of skill use, its start time, and the one-time
// import of the `last_used` frontmatter stamps (ruling D8.1: the stamp is no
// longer written).
crate::migrate::Migration {
    version: 12,
    name: "adr049-skill-uses",
    step: crate::migrate::Step::Rust(uses::migrate_v12),
},
// C8 review: at most one use row per skill, label, session (or task) and
// day (a unique index), and `summary` rows for the retention of old rows.
crate::migrate::Migration {
    version: 13,
    name: "adr049-skill-uses-once",
    step: crate::migrate::Step::Rust(uses::migrate_v13),
},
// ADR-049 C10: learned changes apply without the operator's accept by the
// rules in `apply`. The provenance of each piece of evidence (the source
// session's kind, whether it read an agent message); why a suggestion
// waits; the provenance, repository and revert reason of each applied
// change; the reviewed text of each second review. Suggestions pending at
// this migration wait as before (`earlier`). The per-target automatic mode
// of ADR-042 §6.5 is removed with its table.
crate::migrate::Migration {
    version: 14,
    name: "adr049-learned-changes",
    step: crate::migrate::Step::Sql(
        "ALTER TABLE suggestion_evidence ADD COLUMN session_kind TEXT;
        ALTER TABLE suggestion_evidence ADD COLUMN agent_message INTEGER;
        ALTER TABLE knowledge_evidence ADD COLUMN session_kind TEXT;
        ALTER TABLE knowledge_evidence ADD COLUMN agent_message INTEGER;
        ALTER TABLE suggestions ADD COLUMN wait_reason TEXT;
        ALTER TABLE suggestions ADD COLUMN wait_detail TEXT;
        ALTER TABLE knowledge_suggestions ADD COLUMN wait_reason TEXT;
        ALTER TABLE knowledge_suggestions ADD COLUMN wait_detail TEXT;
        ALTER TABLE auto_edits ADD COLUMN provenance TEXT NOT NULL DEFAULT '[]';
        ALTER TABLE auto_edits ADD COLUMN repository TEXT;
        ALTER TABLE auto_edits ADD COLUMN revert_reason TEXT;
        ALTER TABLE auto_edits ADD COLUMN revert_ref TEXT;
        ALTER TABLE auto_edits ADD COLUMN revert_error TEXT;
        ALTER TABLE auto_reviews ADD COLUMN draft_hash TEXT;
        UPDATE auto_edits SET revert_reason = 'operator' WHERE reverted_at IS NOT NULL;
        UPDATE suggestions SET wait_reason = 'earlier' WHERE status = 'pending';
        UPDATE knowledge_suggestions SET wait_reason = 'earlier' WHERE status = 'pending';
        DROP TABLE IF EXISTS auto_targets",
    ),
}, crate::migrate::Migration {
    version: 15,
    name: "adr049-c10-fix-round",
    // `accepted_at`: the operator accepted the automatic change (its text is
    // his now; no revert reaches it). Suggestions that wait only because
    // they were not decided keep their state.
    step: crate::migrate::Step::Sql("ALTER TABLE auto_edits ADD COLUMN accepted_at TEXT"),
}, crate::migrate::Migration {
    version: 16,
    name: "adr049-s6fix-from-machine",
    // ADR-049 fix round of S6 (N3 b): the node whose learner sweep filed a
    // suggestion (NULL: this node's own). Provenance only; what applies by
    // itself does not change.
    step: crate::migrate::Step::Sql(
        "ALTER TABLE suggestions ADD COLUMN from_machine TEXT;
         ALTER TABLE knowledge_suggestions ADD COLUMN from_machine TEXT",
    ),
}, crate::migrate::Migration {
    version: 17,
    name: "adr049-s11fix-filing-journal",
    // ADR-049 fix round of S11, M6: the replay journal of a forwarded
    // filing: each write's index in its window, the placeholder id it had on
    // the worker and the id it got here; a resent window resumes after the
    // last journalled write with the journalled ids.
    step: crate::migrate::Step::Sql(
        "CREATE TABLE learner_filings (
            machine TEXT NOT NULL,
            window  TEXT NOT NULL,
            idx     INTEGER NOT NULL,
            ph      INTEGER,
            ret     INTEGER,
            ok      INTEGER NOT NULL,
            at      TEXT NOT NULL,
            PRIMARY KEY (machine, window, idx)
        )",
    ),
}, crate::migrate::Migration {
    version: 18,
    name: "adr049-s11fix-filing-parts",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE learner_filing_parts (
            machine TEXT NOT NULL,
            window TEXT NOT NULL,
            part INTEGER NOT NULL,
            payload TEXT NOT NULL,
            PRIMARY KEY (machine, window, part)
        );
        CREATE TABLE learner_skipped_windows (
            machine TEXT NOT NULL,
            window TEXT NOT NULL,
            tries INTEGER NOT NULL,
            reason TEXT NOT NULL,
            skipped_at TEXT NOT NULL,
            PRIMARY KEY (machine, window)
        )",
    ),
}, crate::migrate::Migration {
    version: 19,
    name: "adr049-auto-edit-review",
    step: crate::migrate::Step::Sql(
        "ALTER TABLE auto_edits ADD COLUMN review_id INTEGER;
         ALTER TABLE auto_reviews ADD COLUMN edit_id INTEGER;
         CREATE TABLE swarm_object_transfers (
             head INTEGER PRIMARY KEY, node TEXT NOT NULL, term INTEGER NOT NULL,
             record TEXT NOT NULL UNIQUE, completed_at INTEGER
         )",
    ),
}, crate::migrate::Migration {
    version: 20,
    name: "adr049-backfill-identifiable-auto-edit-reviews",
    step: crate::migrate::Step::Rust(auto_edit::backfill_review_ids),
}, crate::migrate::Migration {
    version: 21,
    name: "remove tool approval publication references",
    step: crate::migrate::Step::Sql(
        "UPDATE repo_outputs SET outcome = 'pending', detail = NULL WHERE outcome = 'awaiting-approval';
         ALTER TABLE repo_outputs DROP COLUMN approval_request;",
    ),
}];

/// This database and its migrations (ADR-043).
pub const SCHEMA: crate::migrate::Schema = crate::migrate::Schema { db: DB_PATH, migrations: MIGRATIONS };

/// The v4 tables. Each is created under a temporary name, filled from the
/// old table (same ids), and renamed over it.
const V4_TABLES: &[(&str, &str, &str)] = &[
    (
        "suggestions",
        "CREATE TABLE suggestions_v4 (
            id                 INTEGER PRIMARY KEY AUTOINCREMENT,
            kind               TEXT NOT NULL CHECK (kind IN ('create','patch')),
            name               TEXT NOT NULL,
            draft              TEXT NOT NULL,
            rationale          TEXT NOT NULL,
            base_hash          TEXT,
            origin             TEXT NOT NULL
                               CHECK (origin IN ('live','backfill','manual','candidate','gap','curator')),
            status             TEXT NOT NULL DEFAULT 'pending'
                               CHECK (status IN ('pending','accepted','rejected','superseded')),
            reject_reason      TEXT,
            superseded_by      INTEGER REFERENCES suggestions(id),
            overrides_rejected INTEGER REFERENCES suggestions(id),
            why_new            TEXT,
            edited             INTEGER NOT NULL DEFAULT 0,
            created_at         TEXT NOT NULL,
            updated_at         TEXT NOT NULL,
            decided_at         TEXT,
            retires            TEXT NOT NULL DEFAULT '[]'
        )",
        "id, kind, name, draft, rationale, base_hash, origin, status, reject_reason, superseded_by,
         overrides_rejected, why_new, edited, created_at, updated_at, decided_at",
    ),
    (
        "suggestion_evidence",
        "CREATE TABLE suggestion_evidence_v4 (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            suggestion_id INTEGER NOT NULL REFERENCES suggestions(id),
            session_id    TEXT,
            source        TEXT NOT NULL CHECK (source IN ('transcript','index','manual','diary','library')),
            agent         TEXT,
            note          TEXT NOT NULL DEFAULT '',
            quotes        TEXT NOT NULL DEFAULT '[]',
            created_at    TEXT NOT NULL
        )",
        "id, suggestion_id, session_id, source, agent, note, quotes, created_at",
    ),
    (
        "review_runs",
        "CREATE TABLE review_runs_v4 (
            id                INTEGER PRIMARY KEY AUTOINCREMENT,
            pass              TEXT NOT NULL CHECK (pass IN ('live','backfill','promote','gap','curate')),
            session_id        TEXT,
            source            TEXT CHECK (source IN ('transcript','index')),
            from_pos          INTEGER,
            to_pos            INTEGER,
            review_session_id TEXT,
            outcome           TEXT NOT NULL,
            created           INTEGER NOT NULL DEFAULT 0,
            evidence_added    INTEGER NOT NULL DEFAULT 0,
            detail            TEXT,
            started_at        TEXT NOT NULL,
            finished_at       TEXT,
            candidate_id      INTEGER
        )",
        "id, pass, session_id, source, from_pos, to_pos, review_session_id, outcome, created, evidence_added,
         detail, started_at, finished_at",
    ),
];

/// Migration 4: rebuild the three tables with their new constraints, on one
/// connection with foreign keys off (a table that other rows reference
/// cannot be dropped and recreated with them on), in one transaction that
/// ends with a foreign key check. Idempotent: a store that already has the
/// new `suggestions` table is left alone, so a crash between the commit and
/// the version row only repeats the check.
fn rebuild_v4(pool: &SqlitePool) -> futures::future::BoxFuture<'_, Result<()>> {
    Box::pin(async move {
        let mut conn = pool.acquire().await?;
        sqlx::query("PRAGMA foreign_keys = OFF").execute(&mut *conn).await?;
        let result = rebuild_v4_tx(&mut conn).await;
        if result.is_err() {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
        }
        sqlx::query("PRAGMA foreign_keys = ON").execute(&mut *conn).await?;
        result
    })
}

async fn rebuild_v4_tx(conn: &mut sqlx::SqliteConnection) -> Result<()> {
    use sqlx::Row;
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
    let current: String =
        sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'suggestions'")
            .fetch_one(&mut *conn)
            .await?;
    if current.contains("'curator'") {
        sqlx::query("COMMIT").execute(&mut *conn).await?;
        return Ok(());
    }
    for (table, create, columns) in V4_TABLES {
        let seq: Option<i64> = sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = ?1")
            .bind(table)
            .fetch_optional(&mut *conn)
            .await?;
        sqlx::query(create).execute(&mut *conn).await?;
        sqlx::query(&format!("INSERT INTO {table}_v4 ({columns}) SELECT {columns} FROM {table}"))
            .execute(&mut *conn)
            .await?;
        sqlx::query(&format!("DROP TABLE {table}")).execute(&mut *conn).await?;
        sqlx::query(&format!("ALTER TABLE {table}_v4 RENAME TO {table}")).execute(&mut *conn).await?;
        // Ids are never reused: keep the old table's AUTOINCREMENT counter.
        if let Some(seq) = seq {
            let kept = sqlx::query("UPDATE sqlite_sequence SET seq = MAX(seq, ?2) WHERE name = ?1")
                .bind(table)
                .bind(seq)
                .execute(&mut *conn)
                .await?;
            if kept.rows_affected() == 0 {
                sqlx::query("INSERT INTO sqlite_sequence (name, seq) VALUES (?1, ?2)")
                    .bind(table)
                    .bind(seq)
                    .execute(&mut *conn)
                    .await?;
            }
        }
    }
    sqlx::query("CREATE INDEX IF NOT EXISTS suggestions_status_name ON suggestions(status, name)")
        .execute(&mut *conn)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS suggestion_evidence_suggestion ON suggestion_evidence(suggestion_id)")
        .execute(&mut *conn)
        .await?;
    let broken = sqlx::query("PRAGMA foreign_key_check").fetch_all(&mut *conn).await?;
    if let Some(row) = broken.first() {
        let table: String = row.try_get(0).unwrap_or_default();
        anyhow::bail!("{} rows break a foreign key after the rebuild (first in {table})", broken.len());
    }
    sqlx::query("COMMIT").execute(&mut *conn).await?;
    Ok(())
}

pub async fn open(workspace_root: &Path) -> Result<SqlitePool> {
    let pool = crate::db::open(&workspace_root.join(DB_PATH)).await?;
    crate::migrate::migrate(&pool, &SCHEMA).await?;
    Ok(pool)
}

/// The random id of this store (see migration 3).
pub async fn store_id(pool: &SqlitePool) -> Result<String> {
    Ok(sqlx::query_scalar("SELECT value FROM store_meta WHERE key = 'store_id'").fetch_one(pool).await?)
}

/// A private copy of the store, migrated to the current schema, for a run
/// that must not write the real one (`skill-gap-learner sweep --dry-run`):
/// the real file is read through a read-only connection (`VACUUM INTO`, a
/// consistent copy that includes the WAL) and never migrated. The copy
/// lives in the returned directory and is deleted with it. A missing store
/// gives an empty, new copy.
pub async fn open_snapshot(workspace_root: &Path) -> Result<(tempfile::TempDir, SqlitePool)> {
    let dir = tempfile::tempdir()?;
    let copy = dir.path().join("skill_learner.db");
    if let Some(ro) = open_read_only(workspace_root).await? {
        sqlx::query("VACUUM INTO ?1").bind(copy.to_string_lossy().as_ref()).execute(&ro).await?;
        ro.close().await;
    }
    let pool = crate::db::open(&copy).await?;
    crate::migrate::migrate(&pool, &SCHEMA).await?;
    Ok((dir, pool))
}

/// The store opened read-only, for read paths that must not create it
/// (the dashboard's lists). `None` when it does not exist yet.
pub async fn open_read_only(workspace_root: &Path) -> Result<Option<SqlitePool>> {
    let path = workspace_root.join(DB_PATH);
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(crate::db::open_read_only(&path).await?))
}

/// Serializes writes to the personal skill tree between Nucleus programs:
/// suggestion accept (its write and the archive moves of the skills it
/// retires), the skill-gap learner's archive of stale agent-created skills,
/// and the dashboard's skill moves. Without it an accept could check a
/// patch's base hash, another writer change the skill, and the accept then
/// replace that version. An advisory `flock` on [`LIBRARY_LOCK_PATH`],
/// released when the value is dropped or the process ends.
pub struct LibraryLock {
    _file: std::fs::File,
}

/// The library write lock file.
pub const LIBRARY_LOCK_PATH: &str = "memory/skill-library.lock";

/// Take the library write lock, waiting up to `wait` for another holder.
pub async fn library_lock(workspace_root: &Path, wait: std::time::Duration) -> Result<LibraryLock> {
    let path = workspace_root.join(LIBRARY_LOCK_PATH);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(LibraryLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
                "the skill library is being written by another Nucleus program ({} is locked); try again in a few minutes",
                path.display()
            ),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}

/// Hex SHA-256 of `bytes`: the base hash a patch suggestion is bound to.
pub fn content_hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}
