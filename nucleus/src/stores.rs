use anyhow::{ensure, Result};
use clap::{Parser, Subcommand};
use nucleus_core::{self as core, migrate::Schema};
use sqlx::SqlitePool;
use std::{
    ffi::OsString,
    future::Future,
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(name = "nucleus stores")]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Open and migrate every workspace store through its owner.
    Migrate {
        /// Workspace root. Defaults to NUCLEUS_WORKSPACE_ROOT from the environment or .env.
        #[arg(long)]
        root: Option<PathBuf>,
    },
}

pub async fn run(args: Vec<OsString>) -> Result<()> {
    let Action::Migrate { root } = Cli::parse_from(args).command;
    let root = match root {
        Some(root) => root,
        None => {
            let _ = dotenvy::dotenv();
            PathBuf::from(std::env::var("NUCLEUS_WORKSPACE_ROOT")?)
        }
    };
    let root = core::config::resolve_workspace_root(&root, None)?;
    core::restore_gate::check("stores", std::slice::from_ref(&root))?;
    migrate(&root).await
}

async fn migrate(root: &Path) -> Result<()> {
    let mut failures = 0;
    macro_rules! store {
        ($schema:path, $open:expr) => {
            failures += usize::from(!migrate_one(root, &$schema, $open).await);
        };
    }
    store!(core::agent_msg::SCHEMA, core::agent_msg::log_db(root));
    store!(core::attention::SCHEMA, core::attention::open(root));
    store!(
        core::approvals::store::SCHEMA,
        core::approvals::store::open(root)
    );
    store!(
        core::backup_offsite::SCHEMA,
        core::backup_offsite::open(root)
    );
    store!(core::broker::alert::SCHEMA, core::broker::alert::open(root));
    store!(core::chore_state::SCHEMA, core::chore_state::open(root));
    store!(
        core::chore_state::MACHINE_SCHEMA,
        core::chore_state::open_machine(root)
    );
    // Work may adopt a legacy database under the name Intake now uses.
    store!(core::work::store::SCHEMA, core::work::store::open(root));
    store!(core::intake::store::SCHEMA, core::intake::store::open(root));
    store!(
        core::services::store::SCHEMA,
        core::services::store::open(root)
    );
    store!(core::models::check::SCHEMA, core::models::check::open(root));
    store!(core::session_index::SCHEMA, core::session_index::open(root));
    store!(core::skill_learner::SCHEMA, core::skill_learner::open(root));
    store!(core::swarm::store::SCHEMA, core::swarm::store::open(root));
    store!(core::tasks::SCHEMA, core::tasks::open(root));
    store!(core::usage::schema::SCHEMA, core::usage::open(root));
    store!(core::vault::check::SCHEMA, core::vault::check::open(root));
    store!(core::vault::index::SCHEMA, async {
        Ok(core::vault::index::Writer::open(root).await?.pool().clone())
    });
    store!(
        core::vault::sync::conflict::SCHEMA,
        core::vault::sync::conflict::open(root)
    );
    store!(
        reminders::store::SCHEMA,
        reminders::store::open(&root.join(reminders::store::SCHEMA.db))
    );
    store!(reminders::commands::SCHEMA, async {
        Ok(reminders::commands::open(root).await?.pool)
    });
    store!(discord::SCHEMA, discord::open_store(root));
    store!(
        gmail::SCHEMA,
        gmail::open_store(&root.join(gmail::SCHEMA.db))
    );
    store!(news_fetcher::store::SCHEMA, news_fetcher::open_store(root));
    store!(
        nucleus_dashboard::CHAT_SCHEMA,
        nucleus_dashboard::open_chat_store(root)
    );
    for db in [
        "memory/whatsapp.db",
        "memory/jobs.db",
        "memory/documents.db",
        "messaging/whatsapp/auth/bot.guard.db",
        "messaging/whatsapp/auth/device.guard.db",
    ] {
        println!("{db} - -> - owned by the bot (created at bot startup)");
    }
    ensure!(failures == 0, "{failures} store(s) failed to migrate");
    Ok(())
}

fn ledger(path: &Path) -> Result<Vec<i64>> {
    if path.try_exists()? {
        generations::schema::ledger_of(path)
    } else {
        Ok(Vec::new())
    }
}

async fn migrate_one(
    root: &Path,
    schema: &Schema,
    open: impl Future<Output = Result<SqlitePool>>,
) -> bool {
    let path = root.join(schema.db);
    let before = ledger(&path);
    let opened = match open.await {
        Ok(pool) => {
            pool.close().await;
            Ok(())
        }
        Err(e) => Err(e),
    };
    let after = ledger(&path);
    let version = |versions: &Result<Vec<i64>>| match versions {
        Ok(versions) => versions.last().copied().unwrap_or(0).to_string(),
        Err(_) => "?".to_owned(),
    };
    let result: Result<()> = (|| {
        before
            .as_ref()
            .map_err(|e| anyhow::anyhow!("reading the previous version: {e:#}"))?;
        opened?;
        let after = after
            .as_ref()
            .map_err(|e| anyhow::anyhow!("reading the resulting version: {e:#}"))?;
        ensure!(
            *after == schema.versions(),
            "migration ledger is incomplete"
        );
        Ok(())
    })();
    let status = match &result {
        Ok(()) => "ok".to_owned(),
        Err(e) => format!("error: {e:#}")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
    };
    println!(
        "{} {} -> {} {status}",
        schema.db,
        version(&before),
        version(&after)
    );
    result.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_second_run_preserves_every_registered_store() {
        core::migrate::install_registry(crate::schemas::ALL);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir(root.join("memory")).unwrap();
        migrate(root).await.unwrap();
        let snapshot = |schema: &&Schema| {
            let path = root.join(schema.db);
            assert_eq!(ledger(&path).unwrap(), schema.versions(), "{}", schema.db);
            std::fs::read(path).unwrap()
        };
        let before: Vec<_> = crate::schemas::ALL.iter().map(snapshot).collect();
        migrate(root).await.unwrap();
        let after: Vec<_> = crate::schemas::ALL.iter().map(snapshot).collect();
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn an_existing_intake_store_stays_at_its_own_path() {
        core::migrate::install_registry(crate::schemas::ALL);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir(root.join("memory")).unwrap();
        let pool = core::intake::store::open(root).await.unwrap();
        sqlx::query(
            "INSERT INTO arrivals (source, external_id, origin, words, received_at, state)
             VALUES ('fixture', '1', 'words', 'keep me', '2026-12-04T00:00:00Z', 'new')",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
        let intake = root.join(core::intake::store::SCHEMA.db);
        migrate(root).await.unwrap();
        assert_eq!(
            ledger(&intake).unwrap(),
            core::intake::store::SCHEMA.versions()
        );
        let pool = core::db::open_read_only(&intake).await.unwrap();
        let words: String =
            sqlx::query_scalar("SELECT words FROM arrivals WHERE source = 'fixture'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(words, "keep me");
        assert_eq!(
            ledger(&root.join(core::work::store::SCHEMA.db)).unwrap(),
            core::work::store::SCHEMA.versions()
        );
    }
}
