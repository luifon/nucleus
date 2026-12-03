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
use std::path::Path;

/// Require a table created by a replayable migration to have the expected
/// DDL, including constraints that SQLite omits from table_info.
pub async fn require_table_definition(
    conn: &mut sqlx::SqliteConnection,
    table: &str,
    expected: &str,
) -> Result<()> {
    let actual: Option<String> = sqlx::query_scalar(
        "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?",
    ).bind(table).fetch_optional(conn).await?;
    let normalize = |sql: &str| {
        sql.replace("CREATE TABLE IF NOT EXISTS ", "CREATE TABLE ")
            .chars().filter(|c| !c.is_ascii_whitespace()).collect::<String>()
    };
    anyhow::ensure!(
        actual.as_deref().is_some_and(|sql| normalize(sql) == normalize(expected)),
        "unexpected schema for {table}: expected the migration's table definition"
    );
    Ok(())
}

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

/// The owning migration list, also used on private reconciliation copies.
pub fn registered_schema(db: &str) -> Option<&'static Schema> {
    REGISTRY.get()?.iter().copied().find(|s| s.db.strip_prefix("memory/").unwrap_or(s.db)==db)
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
/// the registered one ([`check_registered`]), and a database that a newer
/// build has migrated is refused before anything is written
/// ([`SchemaAhead`], the schema fence).
pub async fn migrate(pool: &SqlitePool, schema: &Schema) -> Result<usize> {
    check_registered(schema)?;
    fence_pool(pool, schema).await?;
    // ADR-049 S4: a shared database on a worker is opened query-only; its
    // schema is the primary's, which the clone brings (nothing to migrate).
    let query_only: i64 = sqlx::query_scalar("PRAGMA query_only").fetch_one(pool).await.unwrap_or(0);
    if query_only != 0 {
        return Ok(0);
    }
    migrate_steps(pool, schema.migrations).await
}

// ── the schema fence (ADR-049 C1) ──────────────────────────────────────────
//
// An install stops every writer job and waits for every process of the
// installed binary except the detached task workers before the new build
// migrates a database. A process of an older build that still runs, or one
// started by hand from an older file, must not act on a schema it does not
// know: it refuses to open such a database ([`fence_file`], before the
// connection that would create the write-ahead log, and [`migrate`]), and a
// state change of the task and work stores refuses inside its own
// transaction ([`fence_tx`]). Binaries built before this fence do none of
// this.

/// A database holds migration versions this build does not know: a newer
/// build migrated it. Nothing was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaAhead {
    /// Path relative to the workspace root (`memory/tasks.db`).
    pub db: String,
    /// The versions in the ledger (or in [`ATTEMPTS_TABLE`]) that this
    /// build does not have.
    pub unknown: Vec<i64>,
    /// This build's last version for the database.
    pub known_last: i64,
}

impl std::fmt::Display for SchemaAhead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "schema fence: {} holds migration version(s) {} that this build does not know (its last is {}); a newer build migrated it. This process refuses to use it and wrote nothing to it",
            self.db,
            self.unknown.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(", "),
            self.known_last
        )
    }
}

impl std::error::Error for SchemaAhead {}

/// The versions of `found` that `schema` does not have, sorted.
fn unknown_of(schema: &Schema, found: impl IntoIterator<Item = i64>) -> Vec<i64> {
    let known = schema.versions();
    let mut out: Vec<i64> = found.into_iter().filter(|v| !known.contains(v)).collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn ahead(schema: &Schema, unknown: Vec<i64>) -> Result<()> {
    if unknown.is_empty() {
        return Ok(());
    }
    Err(anyhow::Error::new(SchemaAhead {
        db: schema.db.to_string(),
        unknown,
        known_last: schema.versions().last().copied().unwrap_or(0),
    }))
}

/// The versions recorded in the ledger and in [`ATTEMPTS_TABLE`] of the
/// database behind `conn`; a table that does not exist holds none.
async fn recorded_versions(conn: &mut sqlx::SqliteConnection) -> Result<Vec<i64>> {
    let tables: Vec<String> = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' AND name IN ('schema_migrations', ?1)")
        .bind(ATTEMPTS_TABLE)
        .fetch_all(&mut *conn)
        .await
        .context("reading the database's table list")?;
    let mut out = Vec::new();
    for t in tables {
        let v: Vec<i64> = sqlx::query_scalar(&format!("SELECT version FROM {t}")).fetch_all(&mut *conn).await.with_context(|| format!("reading {t}"))?;
        out.extend(v);
    }
    Ok(out)
}

/// The fence after the pool is open: refuse a database whose ledger or
/// unfinished Rust steps hold a version `schema` does not know.
pub async fn fence_pool(pool: &SqlitePool, schema: &Schema) -> Result<()> {
    let mut conn = pool.acquire().await?;
    let found = recorded_versions(&mut conn).await?;
    ahead(schema, unknown_of(schema, found))
}

/// The registered schema of the database at `path` (a file directly in
/// `<root>/memory/`), when this process installed a registry.
fn registered_for(path: &Path) -> Option<&'static Schema> {
    let all = REGISTRY.get()?;
    crate::restore_gate::root_of_db(path)?;
    let rel = Path::new("memory").join(path.file_name()?);
    all.iter().copied().find(|s| Path::new(s.db) == rel)
}

/// The fence before a database is opened (`crate::db::open` and
/// `open_read_only`): a registered database that exists is read without
/// writing, and refused when it holds a version this build does not know.
///
/// The read writes nothing and creates no file. When the database has no
/// write-ahead log file, every committed page is in the main file, and it is
/// read as an immutable file (no lock, no `-wal` or `-shm` created). When
/// the log file exists (another process has it open, or one ended without a
/// checkpoint), it is read through a read-only connection, which uses the
/// existing log. A version committed between this read and the open is
/// still refused by [`migrate`] and by [`fence_tx`].
pub async fn fence_file(path: &Path) -> Result<()> {
    let Some(schema) = registered_for(path) else { return Ok(()) };
    fence_file_as(path, schema).await
}

/// [`fence_file`] against a given schema (tests of a single crate have no
/// registry).
pub async fn fence_file_as(path: &Path, schema: &Schema) -> Result<()> {
    use sqlx::ConnectOptions;
    if !path.is_file() {
        return Ok(());
    }
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let has_wal = Path::new(&wal).exists();
    let opts = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .immutable(!has_wal)
        .create_if_missing(false)
        .foreign_keys(false)
        .busy_timeout(std::time::Duration::from_secs(5));
    let mut conn = opts.connect().await.with_context(|| format!("reading the migration ledger of {}", path.display()))?;
    let found = recorded_versions(&mut conn).await;
    let _ = sqlx::Connection::close(conn).await;
    ahead(schema, unknown_of(schema, found.with_context(|| format!("reading the migration ledger of {}", path.display()))?))
}

/// The fence inside a state change's own `BEGIN IMMEDIATE` transaction:
/// refuse when the ledger's highest version is above this build's last
/// version for `schema`. A process admitted before an install (a detached
/// task worker of the previous build) changes no state of a database the
/// new build has migrated since; its task ends without a result and the
/// sweep marks it interrupted.
pub async fn fence_tx(conn: &mut sqlx::SqliteConnection, schema: &Schema) -> Result<()> {
    let known_last = schema.versions().last().copied().unwrap_or(0);
    let mut above: Vec<i64> = sqlx::query_scalar("SELECT version FROM schema_migrations WHERE version > ?1 ORDER BY version")
        .bind(known_last)
        .fetch_all(&mut *conn)
        .await
        .context("reading the migration ledger in the transaction")?;
    // An unfinished Rust step of a newer build counts too (fix round L1),
    // as it does at open.
    let attempts: Option<String> = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1")
        .bind(ATTEMPTS_TABLE)
        .fetch_optional(&mut *conn)
        .await?;
    if attempts.is_some() {
        let v: Vec<i64> = sqlx::query_scalar(&format!("SELECT version FROM {ATTEMPTS_TABLE} WHERE version > ?1"))
            .bind(known_last)
            .fetch_all(&mut *conn)
            .await?;
        above.extend(v);
    }
    ahead(schema, unknown_of(schema, above))
}

/// The fence on a connection a module opened itself (after
/// `crate::db::admit`), for the registered database at `path`: refused when
/// its ledger holds a version this build does not know. A module that
/// writes through its own connection calls it before the first write.
pub async fn fence_conn(conn: &mut sqlx::SqliteConnection, path: &Path) -> Result<()> {
    let Some(schema) = registered_for(path) else { return Ok(()) };
    let found = recorded_versions(conn).await?;
    ahead(schema, unknown_of(schema, found))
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
    // ADR-049 fix round of S6: while a database migrates, a forwarded
    // command's request-id triggers are not created on its connections and
    // are dropped at each hand-out (a step that renames or drops a table
    // would leave a temporary trigger on it, which fails a later ALTER);
    // the first hand-out after the migration creates them again.
    let _migrating = crate::swarm::forward::migrating(pool.connect_options().get_filename());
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
                // ADR-049 fix round of S6: no request-id trigger is on the
                // connection during a migration step (see `migrate_steps`).
                crate::swarm::forward::drop_record_triggers(&mut conn).await?;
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

    // ── the schema fence (ADR-049 C1) ──

    static FENCE_MIGRATIONS: [Migration; 2] = [
        Migration { version: 1, name: "t", step: Step::Sql("CREATE TABLE t (id INTEGER PRIMARY KEY)") },
        Migration { version: 2, name: "u", step: Step::Sql("ALTER TABLE t ADD COLUMN u TEXT") },
    ];
    static FENCE_SCHEMA: Schema = Schema { db: "memory/fence.db", migrations: &FENCE_MIGRATIONS };

    /// A database in WAL mode migrated by a "newer build" (versions 1–3),
    /// closed so that its log is checkpointed and removed.
    async fn newer_db(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("fence.db");
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
        // This fixture has one schema writer. Keep its last close serial,
        // so concurrent pooled closes cannot race WAL cleanup before the
        // fence's separate read-only open is tested.
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect_with(opts).await.unwrap();
        migrate_steps(&pool, &FENCE_MIGRATIONS).await.unwrap();
        migrate_steps(&pool, &[Migration { version: 3, name: "newer", step: Step::Sql("ALTER TABLE t ADD COLUMN v TEXT") }])
            .await
            .unwrap();
        close_fixture(pool).await;
        closed(&path).await;
        path
    }

    async fn close_fixture(pool: SqlitePool) {
        let conn = pool.acquire().await.unwrap().detach();
        pool.close().await;
        sqlx::Connection::close(conn).await.unwrap();
    }

    /// Wait until the last connection's close has removed the log files
    /// (SQLite checkpoints and deletes them at the last close).
    async fn closed(path: &Path) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while sidecars(path) != (false, false) {
            assert!(std::time::Instant::now() < deadline, "the log files of {} stayed after the close", path.display());
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    fn sidecars(path: &Path) -> (bool, bool) {
        let side = |s: &str| {
            let mut p = path.as_os_str().to_owned();
            p.push(s);
            Path::new(&p).exists()
        };
        (side("-wal"), side("-shm"))
    }

    /// The fence refuses a database that holds a version this build does
    /// not know before anything is written: the file is unchanged and no
    /// write-ahead log or shared-memory file is created.
    #[tokio::test(flavor = "multi_thread")]
    async fn c1_the_fence_refuses_a_newer_database_without_writing_or_creating_a_log() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let t = tempfile::tempdir().unwrap();
            let path = newer_db(t.path()).await;
            assert_eq!(sidecars(&path), (false, false), "the newer build closed it cleanly");
            let before = std::fs::read(&path).unwrap();
            let e = fence_file_as(&path, &FENCE_SCHEMA).await.unwrap_err();
            let ahead = e.downcast_ref::<SchemaAhead>().expect("the named error");
            assert_eq!((ahead.unknown.clone(), ahead.known_last, ahead.db.as_str()), (vec![3], 2, "memory/fence.db"));
            assert!(e.to_string().contains("schema fence") && e.to_string().contains("wrote nothing"), "{e}");
            assert_eq!(std::fs::read(&path).unwrap(), before, "the database file is unchanged");
            assert_eq!(sidecars(&path), (false, false), "no -wal and no -shm file was created");

            // A database this build knows passes.
            let known = t.path().join("known.db");
            let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect_with(
                sqlx::sqlite::SqliteConnectOptions::new().filename(&known).create_if_missing(true).journal_mode(sqlx::sqlite::SqliteJournalMode::Wal),
            )
            .await
            .unwrap();
            migrate_steps(&pool, &FENCE_MIGRATIONS).await.unwrap();
            close_fixture(pool).await;
            closed(&known).await;
            fence_file_as(&known, &FENCE_SCHEMA).await.unwrap();
            assert_eq!(sidecars(&known), (false, false), "the fence created no file");
            // A database that does not exist yet passes (it is created new).
            fence_file_as(&t.path().join("absent.db"), &FENCE_SCHEMA).await.unwrap();
        })
        .await
        .expect("time limit");
    }

    /// While another process has the database open (its log file exists),
    /// the fence reads through that log: a version committed only in the
    /// log is seen.
    #[tokio::test(flavor = "multi_thread")]
    async fn c1_the_fence_reads_a_version_that_is_only_in_the_log() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let t = tempfile::tempdir().unwrap();
            let path = t.path().join("fence.db");
            let opts = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
                .pragma("wal_autocheckpoint", "0");
            let pool = SqlitePool::connect_with(opts).await.unwrap();
            migrate_steps(&pool, &FENCE_MIGRATIONS).await.unwrap();
            fence_file_as(&path, &FENCE_SCHEMA).await.unwrap();
            migrate_steps(&pool, &[Migration { version: 3, name: "newer", step: Step::Sql("ALTER TABLE t ADD COLUMN v TEXT") }])
                .await
                .unwrap();
            assert!(sidecars(&path).0, "the newer build keeps it open");
            let e = fence_file_as(&path, &FENCE_SCHEMA).await.unwrap_err();
            assert_eq!(e.downcast_ref::<SchemaAhead>().unwrap().unknown, vec![3]);
            pool.close().await;
        })
        .await
        .expect("time limit");
    }

    /// The fence in `migrate` (after the pool is open) and in a state
    /// change's transaction: an unknown version, or an unfinished Rust step
    /// of one, refuses; nothing is migrated or written.
    #[tokio::test]
    async fn c1_migrate_and_a_transaction_refuse_an_unknown_version() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let pool = mem_pool().await;
            migrate_steps(&pool, &FENCE_MIGRATIONS[..1]).await.unwrap();
            sqlx::query("INSERT INTO schema_migrations VALUES (7, 'newer', 'now')").execute(&pool).await.unwrap();
            let e = fence_pool(&pool, &FENCE_SCHEMA).await.unwrap_err();
            assert_eq!(e.downcast_ref::<SchemaAhead>().unwrap().unknown, vec![7]);
            assert!(migrate_steps(&pool, &FENCE_MIGRATIONS).await.is_ok(), "the runner without the fence would apply version 2");
            let pool = mem_pool().await;
            migrate_steps(&pool, &FENCE_MIGRATIONS[..1]).await.unwrap();
            sqlx::query("INSERT INTO schema_migrations VALUES (7, 'newer', 'now')").execute(&pool).await.unwrap();
            let e = migrate(&pool, &FENCE_SCHEMA).await.unwrap_err();
            assert!(e.downcast_ref::<SchemaAhead>().is_some(), "{e:#}");
            let ledger: Vec<i64> = sqlx::query_scalar("SELECT version FROM schema_migrations ORDER BY version").fetch_all(&pool).await.unwrap();
            assert_eq!(ledger, vec![1, 7], "version 2 was not applied");

            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
            let e = fence_tx(&mut *tx, &FENCE_SCHEMA).await.unwrap_err();
            assert_eq!(e.downcast_ref::<SchemaAhead>().unwrap().unknown, vec![7]);
            tx.rollback().await.unwrap();

            // An unfinished Rust step of an unknown version counts as well.
            let pool = mem_pool().await;
            migrate_steps(&pool, &FENCE_MIGRATIONS).await.unwrap();
            sqlx::query(&format!("CREATE TABLE {ATTEMPTS_TABLE} (version INTEGER PRIMARY KEY, name TEXT NOT NULL, started_at TEXT NOT NULL)"))
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(&format!("INSERT INTO {ATTEMPTS_TABLE} VALUES (5, 'newer rust step', 'now')")).execute(&pool).await.unwrap();
            assert_eq!(fence_pool(&pool, &FENCE_SCHEMA).await.unwrap_err().downcast_ref::<SchemaAhead>().unwrap().unknown, vec![5]);
            // Fix round L1: the transaction fence counts it too.
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
            let e = fence_tx(&mut *tx, &FENCE_SCHEMA).await.unwrap_err();
            assert_eq!(e.downcast_ref::<SchemaAhead>().unwrap().unknown, vec![5]);
            tx.rollback().await.unwrap();
            // The known versions pass.
            let pool = mem_pool().await;
            migrate_steps(&pool, &FENCE_MIGRATIONS).await.unwrap();
            fence_pool(&pool, &FENCE_SCHEMA).await.unwrap();
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
            fence_tx(&mut *tx, &FENCE_SCHEMA).await.unwrap();
            tx.rollback().await.unwrap();
        })
        .await
        .expect("time limit");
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
