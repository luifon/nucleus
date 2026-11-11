//! Versioned SQLite migrations (ADR-020).
//!
//! Replaces the per-binary "ensure_schema on every boot" pattern — which
//! could never express *run exactly once*, so every data-moving step
//! (backfills, column drops, value sweeps) re-executed forever — with a
//! `schema_migrations` ledger: each migration runs once, is recorded, and
//! later boots skip it.
//!
//! Baseline convention: each DB's **v1 is its pre-runner `ensure_schema`
//! body verbatim** (CREATE IF NOT EXISTS + tolerated ALTERs + backfills) —
//! intentionally idempotent, so existing DBs that already carry the full
//! schema run it once as a no-op and get the baseline row, while fresh DBs
//! are built by it. From v2 onward migrations are plain, non-idempotent,
//! run-once steps.

use anyhow::{Context, Result, anyhow};
use futures::future::BoxFuture;
use sqlx::SqlitePool;

/// One migration step.
pub enum Step {
    /// One or more `;`-separated SQL statements, applied atomically:
    /// every statement plus the version row run inside a single
    /// `BEGIN IMMEDIATE` transaction — a crash leaves either nothing or
    /// everything. (Statement splitting is naive — don't embed `;` inside
    /// string literals or triggers; use `Rust` for anything exotic.)
    Sql(&'static str),
    /// Arbitrary async Rust against the pool. Runs OUTSIDE the runner's
    /// transaction (it may need multiple connections / its own
    /// transactions; nesting it under a held write-lock would deadlock
    /// against the pool). The version row is recorded only after it
    /// succeeds, so a crash mid-step re-runs it on the next boot:
    /// a `Rust` step MUST therefore be idempotent or internally
    /// transactional. The v1 baselines satisfy this by construction.
    Rust(for<'a> fn(&'a SqlitePool) -> BoxFuture<'a, Result<()>>),
}

pub struct Migration {
    /// Strictly increasing per DB, starting at 1.
    pub version: i64,
    pub name: &'static str,
    pub step: Step,
}

/// One database and the migration list this build applies to it. Every
/// database migrated by this runner declares one `SCHEMA` constant next to
/// its migrations; the `nucleus` binary lists them all (`nucleus
/// schema-versions`), and an install compares that list with each
/// database's `schema_migrations` ledger to decide which databases to
/// snapshot first (ADR-043).
pub struct Schema {
    /// Path relative to the workspace root, e.g. `memory/tasks.db`.
    pub db: &'static str,
    pub migrations: &'static [Migration],
}

impl Schema {
    pub fn versions(&self) -> Vec<i64> {
        self.migrations.iter().map(|m| m.version).collect()
    }
}

/// The ledger of Rust steps that started and have not been recorded as
/// applied (ADR-043, review r3 H3). A `Rust` step commits its own changes
/// before the runner records its version, so a crash or an error between
/// the two leaves a changed database whose `schema_migrations` does not
/// show it. The runner commits a row here before the step runs and removes
/// it in the same transaction that records the version; a row left here is
/// durable evidence that the step may have changed the database. A rollback
/// never keeps such a database in place.
pub const ATTEMPTS_TABLE: &str = "schema_migration_attempts";

/// The registry of the running binary (`nucleus/src/schemas.rs`), when it
/// installed one ([`install_registry`]).
static REGISTRY: std::sync::OnceLock<&'static [&'static Schema]> = std::sync::OnceLock::new();

/// Make `all` the only schemas [`migrate`] applies in this process (review
/// r3 L1). The `nucleus` binary installs its registry at start, so a store
/// whose schema is missing from the registry, or differs from the
/// registered one, fails at its first open instead of running unprotected
/// by the generations' snapshots. A second call is ignored.
pub fn install_registry(all: &'static [&'static Schema]) {
    let _ = REGISTRY.set(all);
}

/// Ok when `schema` is the registered schema of its database, or no
/// registry is installed (tests of a single crate).
pub fn check_registered(schema: &Schema) -> Result<()> {
    match REGISTRY.get() {
        Some(all) => check_in(all, schema),
        None => Ok(()),
    }
}

/// Ok when `schema` is the entry of `all` for its database, with the same
/// versions and names.
pub fn check_in(all: &[&Schema], schema: &Schema) -> Result<()> {
    let Some(r) = all.iter().find(|r| r.db == schema.db) else {
        return Err(anyhow!(
            "{} is migrated but not registered in nucleus/src/schemas.rs, so no update snapshot would protect it (ADR-043)",
            schema.db
        ));
    };
    let same = r.migrations.len() == schema.migrations.len()
        && r.migrations.iter().zip(schema.migrations).all(|(a, b)| a.version == b.version && a.name == b.name);
    if !same {
        return Err(anyhow!("the migrations of {} differ from the ones registered in nucleus/src/schemas.rs (ADR-043)", schema.db));
    }
    Ok(())
}

/// Apply every unapplied migration of `schema`; returns how many ran. The
/// only entry point for a database of the workspace: the schema must be
/// the registered one ([`check_registered`]).
pub async fn migrate(pool: &SqlitePool, schema: &Schema) -> Result<usize> {
    check_registered(schema)?;
    migrate_steps(pool, schema.migrations).await
}

/// Apply all unapplied migrations in order; returns how many ran. Without
/// the registry check: for tests that apply a prefix of a list, and for
/// databases outside the workspace. A store of the workspace calls
/// [`migrate`].
///
/// Concurrency: two processes booting at once serialize on SQLite's write
/// lock (`BEGIN IMMEDIATE` + the pool's 5s busy_timeout); the loser
/// re-checks the ledger inside its transaction and skips. `Rust` steps
/// race benignly (both may run; idempotency absorbs it; `INSERT OR
/// IGNORE` records one row).
pub async fn migrate_steps(pool: &SqlitePool, migrations: &[Migration]) -> Result<usize> {
    for w in migrations.windows(2) {
        if w[1].version <= w[0].version {
            return Err(anyhow!(
                "migrations must be strictly increasing: v{} `{}` follows v{} `{}`",
                w[1].version,
                w[1].name,
                w[0].version,
                w[0].name
            ));
        }
    }

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version    INTEGER PRIMARY KEY,
            name       TEXT NOT NULL,
            applied_at TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await
    .context("creating schema_migrations")?;

    let mut applied = 0usize;
    for m in migrations {
        let done: Option<i64> =
            sqlx::query_scalar("SELECT version FROM schema_migrations WHERE version = ?1")
                .bind(m.version)
                .fetch_optional(pool)
                .await?;
        if done.is_some() {
            continue;
        }

        match &m.step {
            Step::Sql(sql) => {
                let mut conn = pool.acquire().await?;
                sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
                // Re-check inside the write transaction — closes the race
                // where another process applied it between our check and
                // our lock acquisition.
                let dup: Option<i64> = sqlx::query_scalar(
                    "SELECT version FROM schema_migrations WHERE version = ?1",
                )
                .bind(m.version)
                .fetch_optional(&mut *conn)
                .await?;
                if dup.is_some() {
                    sqlx::query("ROLLBACK").execute(&mut *conn).await?;
                    continue;
                }
                let result = async {
                    for stmt in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                        sqlx::query(stmt).execute(&mut *conn).await.with_context(|| {
                            format!("migration v{} `{}` failed on: {stmt}", m.version, m.name)
                        })?;
                    }
                    sqlx::query(
                        "INSERT INTO schema_migrations (version, name, applied_at)
                         VALUES (?1, ?2, ?3)",
                    )
                    .bind(m.version)
                    .bind(m.name)
                    .bind(chrono::Utc::now().to_rfc3339())
                    .execute(&mut *conn)
                    .await?;
                    Ok::<_, anyhow::Error>(())
                }
                .await;
                match result {
                    Ok(()) => {
                        sqlx::query("COMMIT").execute(&mut *conn).await?;
                    }
                    Err(e) => {
                        let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                        return Err(e);
                    }
                }
            }
            Step::Rust(f) => {
                // Durable evidence before the step changes anything (review
                // r3 H3); removed with the version row, in one transaction.
                sqlx::query(&format!(
                    "CREATE TABLE IF NOT EXISTS {ATTEMPTS_TABLE} (
                        version    INTEGER PRIMARY KEY,
                        name       TEXT NOT NULL,
                        started_at TEXT NOT NULL
                    )"
                ))
                .execute(pool)
                .await
                .with_context(|| format!("creating {ATTEMPTS_TABLE}"))?;
                sqlx::query(&format!("INSERT OR REPLACE INTO {ATTEMPTS_TABLE} (version, name, started_at) VALUES (?1, ?2, ?3)"))
                    .bind(m.version)
                    .bind(m.name)
                    .bind(chrono::Utc::now().to_rfc3339())
                    .execute(pool)
                    .await
                    .with_context(|| format!("recording the start of migration v{} `{}`", m.version, m.name))?;
                f(pool)
                    .await
                    .with_context(|| format!("migration v{} `{}`", m.version, m.name))?;
                let mut conn = pool.acquire().await?;
                sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
                let recorded = async {
                    sqlx::query(
                        "INSERT OR IGNORE INTO schema_migrations (version, name, applied_at)
                         VALUES (?1, ?2, ?3)",
                    )
                    .bind(m.version)
                    .bind(m.name)
                    .bind(chrono::Utc::now().to_rfc3339())
                    .execute(&mut *conn)
                    .await?;
                    sqlx::query(&format!("DELETE FROM {ATTEMPTS_TABLE} WHERE version = ?1"))
                        .bind(m.version)
                        .execute(&mut *conn)
                        .await?;
                    Ok::<_, anyhow::Error>(())
                }
                .await;
                match recorded {
                    Ok(()) => {
                        sqlx::query("COMMIT").execute(&mut *conn).await?;
                    }
                    Err(e) => {
                        let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                        return Err(e);
                    }
                }
            }
        }

        tracing::info!(version = m.version, name = m.name, "applied migration");
        applied += 1;
    }
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn mem_pool() -> SqlitePool {
        SqlitePool::connect("sqlite::memory:").await.unwrap()
    }

    fn v1_sql() -> Migration {
        Migration {
            version: 1,
            name: "baseline",
            step: Step::Sql(
                "CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY, v TEXT);
                 CREATE INDEX IF NOT EXISTS idx_t_v ON t(v)",
            ),
        }
    }

    #[tokio::test]
    async fn fresh_db_applies_all_then_reruns_zero() {
        let pool = mem_pool().await;
        let migrations = [
            v1_sql(),
            Migration {
                version: 2,
                name: "add-col",
                step: Step::Sql("ALTER TABLE t ADD COLUMN extra TEXT"),
            },
        ];
        assert_eq!(migrate_steps(&pool, &migrations).await.unwrap(), 2);
        assert_eq!(migrate_steps(&pool, &migrations).await.unwrap(), 0, "second run is a no-op");
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM schema_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 2);
    }

    #[tokio::test]
    async fn rust_step_runs_and_is_recorded() {
        fn step(pool: &SqlitePool) -> BoxFuture<'_, Result<()>> {
            Box::pin(async move {
                sqlx::query("CREATE TABLE IF NOT EXISTS r (id INTEGER PRIMARY KEY)")
                    .execute(pool)
                    .await?;
                Ok(())
            })
        }
        let pool = mem_pool().await;
        let migrations = [Migration { version: 1, name: "rust-baseline", step: Step::Rust(step) }];
        assert_eq!(migrate_steps(&pool, &migrations).await.unwrap(), 1);
        assert_eq!(migrate_steps(&pool, &migrations).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn r3_h3_a_rust_step_leaves_durable_evidence_until_its_version_is_recorded() {
        fn changes_then_fails(pool: &SqlitePool) -> BoxFuture<'_, Result<()>> {
            Box::pin(async move {
                sqlx::query("ALTER TABLE t DROP COLUMN v").execute(pool).await?;
                anyhow::bail!("failed after its change committed")
            })
        }
        fn changes(pool: &SqlitePool) -> BoxFuture<'_, Result<()>> {
            Box::pin(async move {
                sqlx::query("CREATE TABLE IF NOT EXISTS r (id INTEGER PRIMARY KEY)").execute(pool).await?;
                Ok(())
            })
        }
        let pool = mem_pool().await;
        migrate_steps(&pool, &[v1_sql()]).await.unwrap();
        let failing = [v1_sql(), Migration { version: 2, name: "rebuild", step: Step::Rust(changes_then_fails) }];
        assert!(migrate_steps(&pool, &failing).await.is_err());
        let ledger: Vec<i64> = sqlx::query_scalar("SELECT version FROM schema_migrations ORDER BY version").fetch_all(&pool).await.unwrap();
        assert_eq!(ledger, vec![1], "the ledger does not show the committed change");
        let attempts: Vec<i64> =
            sqlx::query_scalar(&format!("SELECT version FROM {ATTEMPTS_TABLE}")).fetch_all(&pool).await.unwrap();
        assert_eq!(attempts, vec![2], "the attempt row shows it");

        let pool = mem_pool().await;
        let ok = [v1_sql(), Migration { version: 2, name: "add", step: Step::Rust(changes) }];
        migrate_steps(&pool, &ok).await.unwrap();
        let left: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {ATTEMPTS_TABLE}")).fetch_one(&pool).await.unwrap();
        assert_eq!(left, 0, "recorded together with the version");
    }

    #[test]
    fn r3_l1_the_registry_refuses_an_unregistered_or_different_schema() {
        static A: [Migration; 1] = [Migration { version: 1, name: "a", step: Step::Sql("SELECT 1") }];
        static A2: [Migration; 1] = [Migration { version: 1, name: "renamed", step: Step::Sql("SELECT 1") }];
        static REG_A: Schema = Schema { db: "memory/a.db", migrations: &A };
        static ALL: [&Schema; 1] = [&REG_A];
        // The installed registry is process-wide; the check it runs is
        // `check_in` (the `nucleus` binary's own registry is tested in
        // nucleus/src/schemas.rs).
        assert!(check_in(&ALL, &REG_A).is_ok());
        let e = check_in(&ALL, &Schema { db: "memory/b.db", migrations: &A }).unwrap_err();
        assert!(format!("{e}").contains("not registered"), "{e}");
        let e = check_in(&ALL, &Schema { db: "memory/a.db", migrations: &A2 }).unwrap_err();
        assert!(format!("{e}").contains("differ"), "{e}");
    }

    #[tokio::test]
    async fn failed_sql_migration_rolls_back_atomically() {
        let pool = mem_pool().await;
        let migrations = [Migration {
            version: 1,
            name: "broken",
            step: Step::Sql("CREATE TABLE good (id INTEGER); SYNTAX ERROR HERE"),
        }];
        assert!(migrate_steps(&pool, &migrations).await.is_err());
        // The CREATE before the failure must have been rolled back.
        let exists: Option<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type='table' AND name='good'",
        )
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert!(exists.is_none(), "partial migration must roll back");
        // And nothing recorded — it retries next boot.
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM schema_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn non_increasing_versions_rejected() {
        let pool = mem_pool().await;
        let migrations = [
            Migration { version: 2, name: "b", step: Step::Sql("SELECT 1") },
            Migration { version: 2, name: "dup", step: Step::Sql("SELECT 1") },
        ];
        assert!(migrate_steps(&pool, &migrations).await.is_err());
    }
}
