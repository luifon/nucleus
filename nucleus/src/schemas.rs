//! Every database the Rust services migrate, with its migration list
//! (ADR-043). `nucleus schema-versions` prints it; an install compares it
//! with each database's `schema_migrations` ledger to decide which
//! databases to snapshot; `nucleus self-test` rehearses the pending
//! migrations of each on a copy.
//!
//! A new database migrated by `nucleus_core::migrate` declares a `SCHEMA`
//! constant next to its migrations, passes it to `migrate::migrate`, and is
//! added here. `main` installs this list as the process's registry
//! (`migrate::install_registry`), so a store whose schema is missing here,
//! or differs from the entry here, fails at its first open (review r3 L1).
//!
//! `memory/whatsapp.db` is not here: the TypeScript WhatsApp bot owns its
//! schema and is deployed outside the generations (ADR-043 §1, footnote 3).

use nucleus_core::migrate::Schema;

pub const ALL: &[&Schema] = &[
    &nucleus_core::agent_msg::SCHEMA,
    &nucleus_core::attention::SCHEMA,
    &nucleus_core::approvals::store::SCHEMA,
    &nucleus_core::backup_offsite::SCHEMA,
    &nucleus_core::broker::alert::SCHEMA,
    &nucleus_core::chore_state::SCHEMA,
    &nucleus_core::chore_state::MACHINE_SCHEMA,
    &nucleus_core::intake::store::SCHEMA,
    &nucleus_core::services::store::SCHEMA,
    &nucleus_core::models::check::SCHEMA,
    &nucleus_core::session_index::SCHEMA,
    &nucleus_core::skill_learner::SCHEMA,
    &nucleus_core::swarm::store::SCHEMA,
    &nucleus_core::tasks::SCHEMA,
    &nucleus_core::usage::schema::SCHEMA,
    &nucleus_core::vault::check::SCHEMA,
    &nucleus_core::vault::index::SCHEMA,
    &nucleus_core::vault::sync::conflict::SCHEMA,
    &nucleus_core::work::store::SCHEMA,
    &reminders::store::SCHEMA,
    &reminders::commands::SCHEMA,
    &discord::SCHEMA,
    &gmail::SCHEMA,
    &news_fetcher::store::SCHEMA,
    &nucleus_dashboard::CHAT_SCHEMA,
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Review r3 L1: each registered schema is checked by what it does, not
    /// by how its source is spelled. A fresh database migrated through the
    /// production runner with the registered schema has exactly the
    /// schema's versions in its ledger, and the registry refuses any other
    /// schema for a database.
    #[tokio::test]
    async fn every_registered_schema_migrates_to_exactly_its_versions() {
        let t = tempfile::tempdir().unwrap();
        for s in ALL {
            assert!(!s.migrations.is_empty(), "{} has no migrations", s.db);
            nucleus_core::migrate::check_in(ALL, s).unwrap();
            let path = t.path().join(s.db.replace('/', "_"));
            let pool = nucleus_core::db::open(&path).await.unwrap();
            let ran = nucleus_core::migrate::migrate_steps(&pool, s.migrations).await.unwrap();
            assert_eq!(ran, s.migrations.len(), "{}", s.db);
            let ledger: Vec<i64> =
                sqlx::query_scalar("SELECT version FROM schema_migrations ORDER BY version").fetch_all(&pool).await.unwrap();
            assert_eq!(ledger, s.versions(), "{}: the ledger after a fresh migration", s.db);
            let attempts: i64 = sqlx::query_scalar(&format!(
                "SELECT count(*) FROM sqlite_master WHERE name = '{}'",
                nucleus_core::migrate::ATTEMPTS_TABLE
            ))
            .fetch_one(&pool)
            .await
            .unwrap();
            if attempts > 0 {
                let open: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {}", nucleus_core::migrate::ATTEMPTS_TABLE))
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                assert_eq!(open, 0, "{}: a completed Rust step leaves no attempt row", s.db);
            }
            pool.close().await;
        }
        let mut dbs: Vec<&str> = ALL.iter().map(|s| s.db).collect();
        dbs.sort_unstable();
        dbs.dedup();
        assert_eq!(dbs.len(), ALL.len(), "a database is listed twice");
    }

    /// ADR-049 S4: every registered store has a kind in the shared list
    /// (`core/src/swarm/shared.rs`): shared, or per machine with a reason.
    #[test]
    fn every_registered_store_is_shared_or_per_machine() {
        for s in ALL {
            assert!(
                nucleus_core::swarm::shared::store(s.db).is_some(),
                "{} is registered but has no kind in core/src/swarm/shared.rs (shared, or per machine with a reason)",
                s.db
            );
        }
    }

    /// The stores open their databases through the registered schema: the
    /// production open functions, run against a temporary root with the
    /// registry checked, leave each ledger at the registered versions.
    #[tokio::test]
    async fn the_production_stores_migrate_their_registered_schema() {
        nucleus_core::migrate::install_registry(ALL);
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        std::fs::create_dir_all(root.join("memory")).unwrap();
        let opened = vec![
            (nucleus_core::approvals::store::SCHEMA.db, nucleus_core::approvals::store::open(root).await.unwrap()),
            (nucleus_core::tasks::SCHEMA.db, nucleus_core::tasks::open(root).await.unwrap()),
            (nucleus_core::chore_state::SCHEMA.db, nucleus_core::chore_state::open(root).await.unwrap()),
            (nucleus_core::session_index::SCHEMA.db, nucleus_core::session_index::open(root).await.unwrap()),
            (nucleus_core::skill_learner::SCHEMA.db, nucleus_core::skill_learner::open(root).await.unwrap()),
            (nucleus_core::swarm::store::SCHEMA.db, nucleus_core::swarm::store::open(root).await.unwrap()),
            (nucleus_core::usage::schema::SCHEMA.db, nucleus_core::usage::open(root).await.unwrap()),
            (nucleus_core::vault::check::SCHEMA.db, nucleus_core::vault::check::open(root).await.unwrap()),
            (nucleus_core::work::store::SCHEMA.db, nucleus_core::work::store::open(root).await.unwrap()),
            (nucleus_core::intake::store::SCHEMA.db, nucleus_core::intake::store::open(root).await.unwrap()),
            (nucleus_core::services::store::SCHEMA.db, nucleus_core::services::store::open(root).await.unwrap()),
            (nucleus_core::models::check::SCHEMA.db, nucleus_core::models::check::open(root).await.unwrap()),
            (nucleus_core::vault::sync::conflict::SCHEMA.db, nucleus_core::vault::sync::conflict::open(root).await.unwrap()),
            (reminders::store::SCHEMA.db, reminders::store::open(&root.join(reminders::store::SCHEMA.db)).await.unwrap()),
            (reminders::commands::SCHEMA.db, reminders::commands::open(root).await.unwrap().pool),
        ];
        for (db, pool) in opened {
            let s = ALL.iter().find(|s| s.db == db).unwrap_or_else(|| panic!("{db} is opened but not registered"));
            let ledger: Vec<i64> =
                sqlx::query_scalar("SELECT version FROM schema_migrations ORDER BY version").fetch_all(&pool).await.unwrap();
            assert_eq!(ledger, s.versions(), "{db}");
            pool.close().await;
        }
    }

    /// ADR-049 C1: with the registry installed (as in every `nucleus`
    /// process), a store refuses a database that a newer build migrated,
    /// before it opens a connection: the open fails with the named error,
    /// the file is unchanged and no write-ahead log is created. The same for
    /// a read-only open.
    #[tokio::test(flavor = "multi_thread")]
    async fn c1_a_store_refuses_a_database_a_newer_build_migrated() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            nucleus_core::migrate::install_registry(ALL);
            let t = tempfile::tempdir().unwrap();
            let root = t.path();
            std::fs::create_dir_all(root.join("memory")).unwrap();
            nucleus_core::tasks::open(root).await.unwrap().close().await;
            let path = root.join(nucleus_core::tasks::TASKS_DB_PATH);
            let newer = nucleus_core::tasks::SCHEMA.versions().last().unwrap() + 1;
            // Write the newer build's migration outside this build's stores.
            // Close the WAL connection before checking for stray sidecars.
            use sqlx::{ConnectOptions, Connection};
            let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
                .connect()
                .await
                .unwrap();
            sqlx::query("INSERT INTO schema_migrations VALUES (?1, 'a newer build', 'now')")
                .bind(newer)
                .execute(&mut conn)
                .await
                .unwrap();
            conn.close().await.unwrap();
            let side = |s: &str| root.join(format!("{}{s}", nucleus_core::tasks::TASKS_DB_PATH)).exists();
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while side("-wal") || side("-shm") {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the fixture's WAL and SHM are removed when its connections close");
            let before = std::fs::read(&path).unwrap();
            for e in [nucleus_core::tasks::open(root).await.unwrap_err(), nucleus_core::tasks::open_read_only(root).await.unwrap_err()] {
                let ahead = e.downcast_ref::<nucleus_core::migrate::SchemaAhead>().unwrap_or_else(|| panic!("not the named error: {e:#}"));
                assert_eq!((ahead.db.as_str(), ahead.unknown.clone()), (nucleus_core::tasks::TASKS_DB_PATH, vec![newer]));
            }
            // Fix round M3: the redaction's own connection is refused the
            // same way (before it is opened).
            let e = nucleus_core::credential_scan::redact::open_for_redaction(&path).await.unwrap_err();
            assert!(e.downcast_ref::<nucleus_core::migrate::SchemaAhead>().is_some(), "{e:#}");
            assert_eq!(std::fs::read(&path).unwrap(), before, "tasks.db is unchanged");
            assert!(!side("-wal") && !side("-shm"), "no log file was created");
        })
        .await
        .expect("time limit");
    }
}
