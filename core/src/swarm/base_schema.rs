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
            "attention.db" => &crate::attention::SCHEMA,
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

/// F-R: the return's schema step for the bot's databases could not run (its
/// runner or module is missing, or the process could not start): an error
/// the return retries and reports, never an uncertain base. Review M3: the
/// cause is one of a closed list, each with the command that repairs it.
#[derive(Debug)]
pub struct ToolUnavailable {
    pub cause: ToolCause,
    pub detail: String,
}
impl ToolUnavailable {
    fn new(cause: ToolCause, detail: impl Into<String>) -> anyhow::Error {
        anyhow::Error::new(ToolUnavailable { cause, detail: detail.into() })
    }
}
impl std::fmt::Display for ToolUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the return's schema step for the bot's databases cannot run: {}; repair: {}", self.detail, self.cause.repair())
    }
}
impl std::error::Error for ToolUnavailable {}

/// Review M3: why the bot's schema tool cannot run, a closed list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolCause {
    /// `messaging/whatsapp/src/migrate_copy.ts` is missing.
    Module,
    /// The bot's runner (`node_modules/tsx`) is not installed.
    Runner,
    /// No Node.js for the bot was found.
    Node,
    /// The process could not start.
    Start,
    /// The module did not load: the runner or a native module failed
    /// before any migration ran (an ABI mismatch after a Node.js upgrade).
    Loader,
}

impl ToolCause {
    /// The cause in a few code-owned words.
    pub fn words(self) -> &'static str {
        match self {
            ToolCause::Module => "the bot's schema module messaging/whatsapp/src/migrate_copy.ts is missing",
            ToolCause::Runner => "the bot's runner (messaging/whatsapp/node_modules/tsx) is not installed",
            ToolCause::Node => "no Node.js for the bot was found",
            ToolCause::Start => "the bot's Node.js could not be started",
            ToolCause::Loader => "the bot's schema module did not load (its runner or a native module failed)",
        }
    }

    /// The command that repairs it (command names in single quotes).
    pub fn repair(self) -> &'static str {
        match self {
            ToolCause::Module => "restore it from the checkout ('git checkout -- messaging/whatsapp/src/migrate_copy.ts'), then run 'nucleus instance check'",
            ToolCause::Runner | ToolCause::Loader => "run 'npm ci' in messaging/whatsapp, then 'nucleus instance check'",
            ToolCause::Node | ToolCause::Start => "set [swarm] whatsapp_node_bin in nucleus.toml to the bot's Node.js, then run 'nucleus instance check'",
        }
    }
}

/// Review M3: how long a return may fail on a tool that cannot run before
/// the operator gets the needs-you line.
pub const TOOL_BOUND: Duration = Duration::from_secs(15 * 60);

/// The record of a return that fails on a tool that cannot run.
pub const TOOL_FILE: &str = "memory/swarm/return-tool.json";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolStuck {
    pub cause: ToolCause,
    /// Wall clock (ms) of the first failure on this cause.
    pub since_wall: i64,
}

/// The cause of `e` when it is a tool that cannot run.
pub fn tool_cause(e: &anyhow::Error) -> Option<ToolCause> {
    e.chain().find_map(|c| c.downcast_ref::<ToolUnavailable>()).map(|t| t.cause)
}

/// After a return step: a failure on a tool that cannot run is recorded
/// (its first time kept while the cause stays), anything else clears it.
pub fn note_step(ws: &Path, cause: Option<ToolCause>, now_wall: i64) {
    let path = ws.join(TOOL_FILE);
    match cause {
        None => {
            let _ = std::fs::remove_file(&path);
        }
        Some(cause) => {
            let since_wall = match stuck(ws) {
                Some(s) if s.cause == cause => s.since_wall,
                _ => now_wall,
            };
            if let Ok(b) = serde_json::to_vec(&ToolStuck { cause, since_wall }) {
                if let Err(e) = super::role::write_private(&path, &b) {
                    tracing::warn!(err = %format!("{e:#}"), "swarm return: the tool record was not written");
                }
            }
        }
    }
}

/// The recorded failure, if any.
pub fn stuck(ws: &Path) -> Option<ToolStuck> {
    serde_json::from_slice(&std::fs::read(ws.join(TOOL_FILE)).ok()?).ok()
}

/// The recorded failure once it has lasted [`TOOL_BOUND`] (the needs-you
/// line), with its age.
pub fn stuck_past_bound(ws: &Path, now_wall: i64) -> Option<(ToolStuck, Duration)> {
    let s = stuck(ws)?;
    let age = Duration::from_millis(now_wall.saturating_sub(s.since_wall).max(0) as u64);
    (age >= TOOL_BOUND).then_some((s, age))
}

/// Review M3: what a return needs for the bot's databases, checked without
/// running anything (the swarm's start check and `nucleus instance check`).
pub fn tool_check(ws: &Path, config: &crate::config::SwarmConfig) -> Result<()> {
    bot_module(ws)?;
    whatsapp_node(ws, config).map_err(|e| ToolUnavailable::new(ToolCause::Node, format!("{e:#}")))?;
    Ok(())
}

/// The bot's package folder, its runner's loader and the schema module, or
/// why they are missing (F-R; also named by `nucleus instance check`).
pub fn bot_module(ws: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let package = ws.join("messaging/whatsapp");
    // Unit workspaces contain databases, not the bot's package: they use
    // this checkout's package. A workspace that has the package uses its own.
    #[cfg(test)]
    let package = if package.exists() { package } else { Path::new(env!("CARGO_MANIFEST_DIR")).join("../messaging/whatsapp") };
    let script = package.join("src/migrate_copy.ts");
    let loader = package.join("node_modules/tsx/dist/loader.mjs");
    if !script.is_file() {
        return Err(ToolUnavailable::new(ToolCause::Module, format!("{} is missing", script.display())));
    }
    if !loader.is_file() {
        return Err(ToolUnavailable::new(ToolCause::Runner, format!("the bot's runner {} is missing; run `npm ci` in {}", loader.display(), package.display())));
    }
    // The module runs its work only when it is the main module, decided by
    // its real path: give it that path (a linked folder would make it a
    // silent no-op).
    let script = script.canonicalize().map_err(|e| ToolUnavailable::new(ToolCause::Module, format!("{}: {e}", script.display())))?;
    Ok((package, loader, script))
}

/// The module's exit status for a failed migration (`migrate_copy.ts`):
/// only this one makes the base uncertain; any other failure is the tool's.
pub const MIGRATION_FAILED_EXIT: i32 = 3;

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
    // F-R: the bot's own module from its sources, with the bot's own runner
    // (tsx, as `npm start` runs the bot): an installed instance has no
    // built `dist`. A tool that cannot run is a `ToolUnavailable` error,
    // which the return retries and reports, never an uncertain base.
    let (package, loader, script) = bot_module(ws)?;
    let config = super::role::Local::load(ws).map(|local| local.cfg).unwrap_or_default();
    let node = whatsapp_node(ws, &config).map_err(|e| ToolUnavailable::new(ToolCause::Node, format!("{e:#}")))?;
    let mut command = tokio::process::Command::new(node);
    command
        .arg("--import")
        .arg(&loader)
        .arg(&script)
        .arg(db)
        .arg(path)
        .current_dir(&package)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let result = command
        .output()
        .await
        .map_err(|e| ToolUnavailable::new(ToolCause::Start, format!("starting the bot's schema module: {e}")))?;
    let stderr = || String::from_utf8_lossy(&result.stderr).chars().take(400).collect::<String>();
    // Review M3: only the module's own "migration failed" status makes the
    // base uncertain; a loader or native-module failure (any other status,
    // or a signal) is a tool that cannot run.
    match result.status.code() {
        Some(0) => Ok(0),
        Some(MIGRATION_FAILED_EXIT) => anyhow::bail!("the bot schema migration failed: {}", stderr()),
        other => Err(ToolUnavailable::new(ToolCause::Loader, format!("the module ended with {} before any migration ran: {}", other.map_or("a signal".to_string(), |c| format!("status {c}")), stderr()))),
    }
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
        // F-R: a tool that cannot run is retried and reported by the return
        // step, never recorded as a failed (uncertain) base.
        Err(error) if error.chain().any(|c| c.downcast_ref::<ToolUnavailable>().is_some()) => Err(error),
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
mod f_r_tests {
    use super::*;

    /// A workspace laid out as an installed instance: the bot's package with
    /// its sources and its own dependencies, no `dist` (nothing builds it).
    fn installed_layout(ws: &Path, with_loader: bool) {
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../messaging/whatsapp").canonicalize().unwrap();
        let pkg = ws.join("messaging/whatsapp");
        std::fs::create_dir_all(&pkg).unwrap();
        for entry in ["src", "package.json", "tsconfig.json"] {
            std::os::unix::fs::symlink(checkout.join(entry), pkg.join(entry)).unwrap();
        }
        if with_loader {
            std::os::unix::fs::symlink(checkout.join("node_modules"), pkg.join("node_modules")).unwrap();
        }
        assert!(!pkg.join("dist").exists());
    }

    async fn private_copy(ws: &Path) -> PathBuf {
        let private = ws.join("memory/swarm/return-base/schema/current-whatsapp.db");
        std::fs::create_dir_all(private.parent().unwrap()).unwrap();
        crate::db::open(&private).await.unwrap().close().await;
        private
    }

    /// F-R (takeover acceptance preparation): the return's schema step for
    /// the bot's databases runs the bot's own module from its sources with
    /// the bot's runner (tsx), as the bot itself runs; it needs no built
    /// `dist`, which nothing in an installed instance produces.
    #[tokio::test]
    async fn f_r_the_schema_step_runs_in_an_installed_layout() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().canonicalize().unwrap();
        installed_layout(&ws, true);
        let private = private_copy(&ws).await;
        migrate_copy(&ws, "whatsapp.db", &private).await.expect("the schema step runs without dist");
        let pool = crate::db::open(&private).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = 'outbound_queue'").fetch_one(&pool).await.unwrap();
        pool.close().await;
        assert_eq!(n, 1, "the bot's owner created its schema");
    }

    /// F-R: when the tool cannot run (here: the bot's dependencies are not
    /// installed), the step is an error the return retries and reports,
    /// never a silent "uncertain" (it marked the whole return uncertain).
    #[tokio::test]
    async fn f_r_a_tool_that_cannot_run_is_an_error_not_an_uncertain_base() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().canonicalize().unwrap();
        installed_layout(&ws, false);
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        let current = ws.join("memory/whatsapp.db");
        crate::db::open(&current).await.unwrap().close().await;
        let kept = ws.join("kept-whatsapp.db");
        std::fs::copy(&current, &kept).unwrap();
        let r = prepare(&ws, "whatsapp.db", &current, Base::Kept(kept), Duration::from_secs(30)).await;
        let e = match r {
            Ok(p) => panic!("prepared (evolved {}) although the tool cannot run", p.evolved),
            Err(e) => format!("{e:#}"),
        };
        assert!(e.contains("cannot run") && e.contains("npm ci"), "{e}");
        assert!(!failed(&ws, "whatsapp.db").exists(), "no failed mark: the next step tries again");
    }
}

#[cfg(test)]
mod m3_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Review M3: a return that fails on a tool that cannot run gets ONE
    /// needs-you line after the bound, naming the cause and the command
    /// that repairs it; a step that gets past it clears the line. The start
    /// check names the missing piece before any return needs it.
    #[tokio::test]
    async fn m3_a_stuck_return_gets_one_line_after_the_bound() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        std::fs::create_dir_all(ws.join("memory/swarm")).unwrap();
        // The start check (and `nucleus instance check`, which calls it):
        // the runner is missing in a package without node_modules.
        let pkg = ws.join("messaging/whatsapp/src");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("migrate_copy.ts"), "").unwrap();
        let e = tool_check(ws, &Default::default()).unwrap_err();
        assert_eq!(tool_cause(&e), Some(ToolCause::Runner));
        assert!(format!("{e:#}").contains("'npm ci'"), "{e:#}");
        let source = crate::needs_you::sources::ReturnTool { workspace_root: ws.to_path_buf() };
        use crate::needs_you::Source;
        let t0 = chrono::Utc::now().timestamp_millis() - 10 * 60 * 1000;
        note_step(ws, Some(ToolCause::Runner), t0);
        assert!(source.pending().await.unwrap().is_empty(), "within the bound: no line yet");
        // The same cause again keeps its first time; past the bound, one line.
        note_step(ws, Some(ToolCause::Runner), t0 + 60_000);
        assert_eq!(stuck(ws).unwrap().since_wall, t0);
        note_step(ws, Some(ToolCause::Runner), t0 - 6 * 60 * 1000);
        let rec = stuck(ws).unwrap();
        assert_eq!(rec.since_wall, t0, "the first time is kept");
        std::fs::write(ws.join(TOOL_FILE), serde_json::to_vec(&ToolStuck { cause: ToolCause::Runner, since_wall: t0 - 6 * 60 * 1000 }).unwrap()).unwrap();
        let lines = source.pending().await.unwrap();
        assert_eq!(lines.len(), 1);
        let text = lines[0].pending.line().text;
        assert!(text.contains("tsx") && text.contains("'npm ci'") && text.contains("may not be primary"), "{text}");
        assert_eq!(lines[0].pending.line().route, crate::needs_you::RETURN_TOOL_ROUTE, "the daily message carries it");
        // Another cause starts its own time.
        note_step(ws, Some(ToolCause::Node), t0 + 1);
        assert_eq!(stuck(ws).unwrap(), ToolStuck { cause: ToolCause::Node, since_wall: t0 + 1 });
        // A step that gets past it clears it.
        note_step(ws, None, t0 + 2);
        assert!(stuck(ws).is_none());
        assert!(source.pending().await.unwrap().is_empty());
    }

    /// Review M3, the classification gap: a module that ends before any
    /// migration ran (a loader crash, a native module of another Node.js
    /// ABI: any status but the module's own "migration failed" 3) is a tool
    /// that cannot run, never an uncertain base; status 3 is a failed
    /// migration.
    #[tokio::test]
    async fn m3_a_loader_failure_is_the_tools_not_the_migrations() {
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../messaging/whatsapp").canonicalize().unwrap();
        for (status, tool) in [(1, true), (4, true), (MIGRATION_FAILED_EXIT, false)] {
            let d = tempfile::tempdir().unwrap();
            let ws = d.path().canonicalize().unwrap();
            let pkg = ws.join("messaging/whatsapp");
            std::fs::create_dir_all(pkg.join("node_modules/tsx/dist")).unwrap();
            std::fs::write(pkg.join("node_modules/tsx/dist/loader.mjs"), "").unwrap();
            std::os::unix::fs::symlink(checkout.join("src"), pkg.join("src")).unwrap();
            let node = ws.join("fake-node");
            std::fs::write(&node, format!("#!/bin/sh\necho 'Error: NODE_MODULE_VERSION 115' >&2\nexit {status}\n")).unwrap();
            std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(ws.join("nucleus.toml"), format!("[swarm]\nwhatsapp_node_bin = \"{}\"\n", node.display())).unwrap();
            let private = ws.join("memory/swarm/return-base/schema/current-whatsapp.db");
            std::fs::create_dir_all(private.parent().unwrap()).unwrap();
            let e = migrate_copy(&ws, "whatsapp.db", &private).await.unwrap_err();
            assert_eq!(tool_cause(&e), if tool { Some(ToolCause::Loader) } else { None }, "status {status}: {e:#}");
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
