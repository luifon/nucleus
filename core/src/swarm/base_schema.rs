//! Schema preparation for S10: only private snapshots are migrated. The
//! hash-selected kept file, and the returning node's serving file, are inputs.
use super::{
    changes::{Base, COMPARE_DIR, RETURN_BASE_DIR},
    compare,
};
use anyhow::{Context, Result};
use sqlx::Connection;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

fn folder(ws: &Path) -> PathBuf {
    ws.join(RETURN_BASE_DIR).join("schema")
}
fn failed(ws: &Path, db: &str) -> PathBuf {
    folder(ws).join(format!("{db}.failed"))
}
pub fn current(ws: &Path, db: &str) -> PathBuf {
    let normalized = folder(ws).join(format!("current-{db}"));
    if normalized.exists() && !failed(ws, db).exists() {
        normalized
    } else {
        ws.join("memory").join(db)
    }
}
fn kind(ws: &Path, db: &str) -> Option<String> {
    std::fs::read_to_string(folder(ws).join(format!("{db}.kind"))).ok()
}
pub fn base(ws: &Path, db: &str) -> Option<PathBuf> {
    if failed(ws, db).exists() || kind(ws, db).as_deref() == Some("primary-copy") {
        return None;
    }
    let normalized = folder(ws).join(format!("base-{db}"));
    if normalized.exists() && !failed(ws, db).exists() {
        Some(normalized)
    } else {
        let raw = ws.join(RETURN_BASE_DIR).join(db);
        raw.exists().then_some(raw)
    }
}
pub fn primary_copy(ws: &Path, db: &str) -> Option<PathBuf> {
    if base(ws, db).is_some() {
        return None;
    }
    let normalized = folder(ws).join(format!("base-{db}"));
    let raw = ws.join(COMPARE_DIR).join(db);
    if !failed(ws, db).exists()
        && kind(ws, db).as_deref() == Some("primary-copy")
        && normalized.exists()
    {
        Some(normalized)
    } else {
        raw.exists().then_some(raw)
    }
}

fn schema(db: &str) -> Option<&'static crate::migrate::Schema> {
    crate::migrate::registered_schema(db).or_else(|| {
        Some(match db {
            "tasks.db" => &crate::tasks::SCHEMA,
            "work.db" => &crate::work::store::SCHEMA,
            "intake.db" => &crate::intake::store::SCHEMA,
            "agent_messages.db" => &crate::agent_msg::SCHEMA,
            "chore_state.db" => &crate::chore_state::SCHEMA,
            "services.db" => &crate::services::store::SCHEMA,
            "models.db" => &crate::models::check::SCHEMA,
            "skill_learner.db" => &crate::skill_learner::SCHEMA,
            "vault_check.db" => &crate::vault::check::SCHEMA,
            _ => return None,
        })
    })
}

/// Column definitions of ordinary data tables, excluding migration/runtime
/// metadata. Both snapshots have run the very same owner migrations.
async fn shape(
    path: &Path,
) -> Result<BTreeMap<String, Vec<(String, String, i64, Option<String>, i64)>>> {
    let mut c = compare::open_ro(path).await?;
    let mut result = BTreeMap::new();
    for table in compare::tables(&mut c).await? {
        if super::rules::EVERY_DB.iter().any(|r| r.table == table) {
            continue;
        }
        let columns=sqlx::query_as(&format!("SELECT name,type,\"notnull\",dflt_value,pk FROM pragma_table_info('{table}') ORDER BY cid")).fetch_all(&mut c).await?;
        result.insert(table, columns);
    }
    c.close().await?;
    Ok(result)
}

async fn snapshot(source: &Path, target: &Path) -> Result<()> {
    crate::restore_gate::admit_db(source)?;
    let mut ro = compare::open_ro(source).await?;
    let result = sqlx::query("VACUUM INTO ?1")
        .bind(target.to_string_lossy().as_ref())
        .execute(&mut ro)
        .await;
    ro.close().await?;
    result?;
    Ok(())
}

/// Resolve the same Node installation as the bot. An explicit instance
/// binding works even in the reporter's small service PATH.
pub fn whatsapp_node(ws: &Path, config: &crate::config::SwarmConfig) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let runnable = |path: &Path| {
        path.is_absolute() && path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if let Some(path) = &config.whatsapp_node_bin {
        let path = crate::config::expand_home(path);
        anyhow::ensure!(runnable(&path), "the configured [swarm] whatsapp_node_bin is not an executable absolute path");
        return path.canonicalize().context("resolving the configured bot Node.js");
    }
    // The bot records its executable once it has initialized. This covers
    // a version manager even though the reporter is not a login job.
    if let Ok(text) = std::fs::read_to_string(ws.join("memory/swarm/whatsapp-node-path")) {
        let path = PathBuf::from(text.trim());
        if runnable(&path) {
            return path.canonicalize().context("resolving the bot Node.js");
        }
    }
    let system = ["/usr/bin/node", "/usr/local/bin/node", "/opt/homebrew/bin/node"];
    system.into_iter().map(PathBuf::from).find(|path| runnable(path))
        .context("Node.js for the WhatsApp schema is missing; set [swarm] whatsapp_node_bin to the bot executable")
}

pub(crate) async fn migrate_copy(ws: &Path, db: &str, path: &Path) -> Result<usize> {
    if let Some(schema) = schema(db) {
        let pool = crate::db::open(path).await?;
        let result = crate::migrate::migrate(&pool, schema).await;
        pool.close().await;
        return result;
    }
    anyhow::ensure!(
        ["whatsapp.db", "jobs.db", "documents.db"].contains(&db),
        "no owning schema migrator is registered for {db}"
    );
    let script = ws.join("messaging/whatsapp/dist/migrate_copy.js");
    // Unit workspaces contain databases, not deployed code. This selects
    // the same built owner module from this checkout, without a test bypass
    // of migration, role, transport or the live-instance interlock.
    #[cfg(test)]
    let script = if script.exists() {
        script
    } else {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../messaging/whatsapp/dist/migrate_copy.js")
    };
    anyhow::ensure!(
        script.is_file(),
        "the WhatsApp schema-only migration module is unavailable; build the local bot package"
    );
    let config = super::role::Local::load(ws).map(|local| local.cfg).unwrap_or_default();
    let node = whatsapp_node(ws, &config)?;
    let mut command = tokio::process::Command::new(node);
    command
        .arg(script)
        .arg(db)
        .arg(path)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let result = command
        .output()
        .await
        .context("starting the local schema-only bot module")?;
    anyhow::ensure!(
        result.status.success(),
        "the bot schema migration failed: {}",
        String::from_utf8_lossy(&result.stderr)
            .chars()
            .take(400)
            .collect::<String>()
    );
    Ok(0)
}

async fn normalize(
    ws: &Path,
    db: &str,
    source: &Path,
    target: &Path,
    limit: Duration,
) -> Result<usize> {
    let tmp = target.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    let result = tokio::time::timeout(limit, async {
        snapshot(source, &tmp).await?;
        let count = migrate_copy(ws, db, &tmp).await?;
        let pool = crate::db::open(&tmp).await?;
        let result = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&pool)
            .await;
        pool.close().await;
        result?;
        std::fs::rename(&tmp, target)?;
        Ok(count)
    })
    .await
    .context("the private base migration exceeded base_migrate_timeout")
    .and_then(|result| result);
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", tmp.display()));
    }
    result
}

pub struct Prepared {
    pub base: Base,
    pub current: PathBuf,
    pub evolved: bool,
}

/// Failure of a certain base selects the existing primary-copy path. A
/// failing primary-copy migration still gives the operator a strict raw
/// comparison; it never blocks comparisons of other databases.
pub async fn prepare(
    ws: &Path,
    db: &str,
    raw_current: &Path,
    selected: Base,
    limit: Duration,
) -> Result<Prepared> {
    std::fs::create_dir_all(folder(ws))?;
    let selected = if failed(ws, db).exists() {
        let p = ws.join(COMPARE_DIR).join(db);
        if p.exists() {
            Base::PrimaryCopy(p)
        } else {
            Base::None
        }
    } else {
        selected
    };
    let (input, certain) = match &selected {
        Base::Kept(p) | Base::Promotion(p) => (p, true),
        Base::PrimaryCopy(p) => (p, false),
        Base::None => {
            return Ok(Prepared {
                base: Base::None,
                current: raw_current.into(),
                evolved: false,
            })
        }
    };
    let normalized_current = folder(ws).join(format!("current-{db}"));
    let normalized_base = folder(ws).join(format!("base-{db}"));
    let result: Result<bool> = async {
        let original = shape(input).await?;
        let current_count = normalize(ws, db, raw_current, &normalized_current, limit).await?;
        let base_count = normalize(ws, db, input, &normalized_base, limit).await?;
        let target = shape(&normalized_current).await?;
        anyhow::ensure!(
            shape(&normalized_base).await? == target,
            "the owner migration did not produce the current schema for {db}"
        );
        Ok(original != target || base_count > 0 || current_count > 0)
    }
    .await;
    match result {
        Ok(evolved) => {
            super::role::write_private(
                &folder(ws).join(format!("{db}.kind")),
                if certain { b"hash" } else { b"primary-copy" },
            )?;
            let _ = std::fs::remove_file(failed(ws, db));
            Ok(Prepared {
                base: if certain {
                    Base::Kept(normalized_base)
                } else {
                    Base::PrimaryCopy(normalized_base)
                },
                current: normalized_current,
                evolved,
            })
        }
        Err(error) => {
            super::role::write_private(&failed(ws, db), format!("{error:#}").as_bytes())?;
            let primary = ws.join(COMPARE_DIR).join(db);
            Ok(Prepared {
                base: if primary.exists() {
                    Base::PrimaryCopy(primary)
                } else {
                    Base::None
                },
                current: raw_current.into(),
                evolved: true,
            })
        }
    }
}

#[cfg(test)]
mod runtime_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn the_instance_node_binding_does_not_need_reporter_path() {
        let workspace = tempfile::tempdir().unwrap();
        let executable = workspace.path().join("version-manager/bin/node");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = crate::config::SwarmConfig {
            whatsapp_node_bin: Some(executable.display().to_string()),
            ..Default::default()
        };
        assert_eq!(whatsapp_node(workspace.path(), &config).unwrap(), executable.canonicalize().unwrap());
        std::fs::remove_file(&executable).unwrap();
        assert!(whatsapp_node(workspace.path(), &config).is_err());
    }
}
