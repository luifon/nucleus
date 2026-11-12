//! `nucleus self-test` (ADR-043 §3, footnote 2): what the window checks
//! about a build, without writing to the operator's databases and without
//! sending anything.
//!
//! 1. `[generations]` and the full settings load (`nucleus.toml`, `.env`),
//!    as every service loads them at start.
//! 2. The schema registry is valid: no database twice, every migration list
//!    strictly increasing, every path a `memory/<name>.db`.
//! 3. For every registered database that exists: its ledger holds no
//!    version this build does not know (the build would run against a
//!    schema it does not know), and the migrations this build has not
//!    applied yet run without error on a private copy (online backup API
//!    into a temporary directory). A database larger than
//!    `[generations] rehearse_max_bytes` is only read.

use crate::schema::{self, SchemaVersions};
use anyhow::{Context, Result, bail};
use nucleus_core::migrate::Schema;
use std::collections::BTreeSet;
use std::path::Path;

pub async fn run(root: &Path, schemas: &[&Schema], check_settings: bool) -> Result<Vec<String>> {
    let mut report = Vec::new();
    let cfg = nucleus_core::config::load_generations(root)?;
    report.push("generations config: ok".to_string());

    if check_settings {
        std::env::set_current_dir(root).with_context(|| format!("entering {}", root.display()))?;
        nucleus_core::config::Settings::load().context("loading the settings")?;
        report.push("settings: ok".to_string());
    }

    SchemaVersions::from_schemas(schemas)?;
    for s in schemas {
        for w in s.migrations.windows(2) {
            if w[1].version <= w[0].version {
                bail!("{}: migrations are not strictly increasing (v{} after v{})", s.db, w[1].version, w[0].version);
            }
        }
    }
    report.push(format!("schema registry: {} databases", schemas.len()));

    let tmp = tempfile::tempdir()?;
    for s in schemas {
        let path = root.join(s.db);
        if !path.exists() {
            continue;
        }
        let ledger = schema::ledger_of(&path).with_context(|| format!("reading {}", s.db))?;
        let known: BTreeSet<i64> = s.versions().into_iter().collect();
        let unknown: Vec<i64> = ledger.iter().copied().filter(|v| !known.contains(v)).collect();
        if !unknown.is_empty() {
            bail!("{} holds migrations {:?} that this build does not know", s.db, unknown);
        }
        let have: BTreeSet<i64> = ledger.into_iter().collect();
        let pending: Vec<i64> = known.iter().copied().filter(|v| !have.contains(v)).collect();
        if pending.is_empty() {
            report.push(format!("{}: up to date", s.db));
            continue;
        }
        let size = std::fs::metadata(&path)?.len();
        if size > cfg.rehearse_max_bytes {
            report.push(format!("{}: {} migrations pending, not rehearsed ({size} bytes)", s.db, pending.len()));
            continue;
        }
        let copy = tmp.path().join(s.db);
        backup::sqlite::snapshot(&path, &copy).with_context(|| format!("copying {}", s.db))?;
        let pool = nucleus_core::db::open(&copy).await?;
        let res = nucleus_core::migrate::migrate(&pool, s).await;
        pool.close().await;
        res.with_context(|| format!("{}: the pending migrations {:?} fail on a copy", s.db, pending))?;
        report.push(format!("{}: migrations {:?} rehearsed on a copy", s.db, pending));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nucleus_core::migrate::{Migration, Step};

    static GOOD: &[Migration] = &[
        Migration { version: 1, name: "base", step: Step::Sql("CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY)") },
        Migration { version: 2, name: "col", step: Step::Sql("ALTER TABLE t ADD COLUMN x TEXT") },
    ];
    static BAD: &[Migration] = &[
        Migration { version: 1, name: "base", step: Step::Sql("CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY)") },
        Migration { version: 2, name: "broken", step: Step::Sql("ALTER TABLE missing ADD COLUMN x TEXT") },
    ];
    static OLD: &[Migration] = &[Migration { version: 1, name: "base", step: Step::Sql("CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY)") }];

    async fn root_with_v1() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("memory")).unwrap();
        let pool = nucleus_core::db::open(&t.path().join("memory/t.db")).await.unwrap();
        nucleus_core::migrate::migrate_steps(&pool, OLD).await.unwrap();
        pool.close().await;
        t
    }

    fn ledger(root: &Path) -> Vec<i64> {
        schema::ledger_of(&root.join("memory/t.db")).unwrap()
    }

    #[tokio::test]
    async fn rehearses_pending_migrations_on_a_copy_only() {
        let t = root_with_v1().await;
        let good = Schema { db: "memory/t.db", migrations: GOOD };
        let r = run(t.path(), &[&good], false).await.unwrap();
        assert!(r.iter().any(|l| l.contains("[2] rehearsed")), "{r:?}");
        assert_eq!(ledger(t.path()), vec![1], "the live database is not migrated");

        let bad = Schema { db: "memory/t.db", migrations: BAD };
        let e = run(t.path(), &[&bad], false).await.unwrap_err();
        assert!(format!("{e:#}").contains("fail on a copy"), "{e:#}");
        assert_eq!(ledger(t.path()), vec![1]);
    }

    #[tokio::test]
    async fn a_database_ahead_of_the_build_fails() {
        let t = root_with_v1().await;
        let good = Schema { db: "memory/t.db", migrations: GOOD };
        let pool = nucleus_core::db::open(&t.path().join("memory/t.db")).await.unwrap();
        nucleus_core::migrate::migrate_steps(&pool, GOOD).await.unwrap();
        pool.close().await;
        let old = Schema { db: "memory/t.db", migrations: OLD };
        assert!(run(t.path(), &[&old], false).await.is_err());
        assert!(run(t.path(), &[&good], false).await.is_ok());
    }
}
