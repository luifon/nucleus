//! `nucleus stores`: the workspace databases that this build migrates
//! (`nucleus/src/schemas.rs`).
//!
//! - `migrate` opens and migrates every store through its owner.
//! - `pending` lists the databases that this build's migrations would
//!   change: a database that exists and whose `schema_migrations` ledger
//!   lacks one of this build's versions. A database that holds a version this
//!   build does not know (a newer build migrated it) is an error.
//! - `copy --to DIR` writes a consistent copy (`VACUUM INTO`) of each
//!   database that `pending` lists into DIR, and checks each copy.
//!
//! `tools/build.sh` runs `pending` and `copy` with the new build before it
//! installs it, so the operator can put the previous databases back by hand
//! when the new build fails.

use anyhow::{bail, ensure, Context, Result};
use clap::{Parser, Subcommand};
use nucleus_core::{self as core, migrate::Schema};
use rusqlite::{Connection, OpenFlags};
use sqlx::SqlitePool;
use std::{
    ffi::OsString,
    future::Future,
    path::{Path, PathBuf},
    time::Duration,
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
    /// List the databases this build's migrations would change, one line
    /// each: `<db> <current version> -> <this build's version>`. Reads only.
    /// Exits non-zero when a database holds a version this build does not
    /// know.
    Pending {
        /// Workspace root. Defaults to NUCLEUS_WORKSPACE_ROOT from the environment or .env.
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Copy every database `pending` lists into DIR with `VACUUM INTO`, and
    /// check each copy with `PRAGMA quick_check`. DIR must not exist or be
    /// empty; nothing is created when no database would change.
    Copy {
        /// Workspace root. Defaults to NUCLEUS_WORKSPACE_ROOT from the environment or .env.
        #[arg(long)]
        root: Option<PathBuf>,
        /// The folder for the copies.
        #[arg(long)]
        to: PathBuf,
    },
}

fn workspace(root: Option<PathBuf>) -> Result<PathBuf> {
    let root = match root {
        Some(root) => root,
        None => {
            let _ = dotenvy::dotenv();
            PathBuf::from(std::env::var("NUCLEUS_WORKSPACE_ROOT")?)
        }
    };
    let root = core::config::resolve_workspace_root(&root, None)?;
    core::legacy_state::check(std::slice::from_ref(&root))?;
    Ok(root)
}

pub async fn run(args: Vec<OsString>) -> Result<()> {
    match Cli::parse_from(args).command {
        Action::Migrate { root } => migrate(&workspace(root)?).await,
        Action::Pending { root } => {
            for p in pending(&workspace(root)?, crate::schemas::ALL)? {
                println!("{} {} -> {}", p.schema.db, p.current, p.schema.versions().last().copied().unwrap_or(0));
            }
            Ok(())
        }
        Action::Copy { root, to } => {
            let root = workspace(root)?;
            let changes = pending(&root, crate::schemas::ALL)?;
            if changes.is_empty() {
                println!("no database changes; nothing copied");
                return Ok(());
            }
            for (db, dest) in copy(&root, &changes, &to)? {
                println!("copied {db} -> {}", dest.display());
            }
            Ok(())
        }
    }
}

/// A database that this build's migrations would change.
pub struct Pending {
    pub schema: &'static Schema,
    /// The highest version in its ledger (0: none).
    pub current: i64,
}

/// The registered databases under `root` that this build would migrate.
/// The list on another machine (`[needs_me] mode = "remote"`, ADR-051) is
/// left out, as `migrate` does not open it.
pub fn pending(root: &Path, schemas: &'static [&'static Schema]) -> Result<Vec<Pending>> {
    let remote_list = core::attention::remote::Remote::for_workspace(root)
        .context("reading the needs_me settings")?
        .is_some();
    let mut out = Vec::new();
    for schema in schemas {
        if remote_list && schema.db == core::attention::SCHEMA.db {
            continue;
        }
        let path = root.join(schema.db);
        if !path.try_exists()? {
            continue;
        }
        let recorded = recorded_versions(&path)?;
        let known = schema.versions();
        let unknown: Vec<i64> = recorded.iter().copied().filter(|v| !known.contains(v)).collect();
        if !unknown.is_empty() {
            bail!(
                "{} holds migration version(s) {:?} that this build does not know (its last is {}); a newer build migrated it",
                schema.db,
                unknown,
                known.last().copied().unwrap_or(0)
            );
        }
        if known.iter().any(|v| !recorded.contains(v)) {
            out.push(Pending { schema, current: recorded.iter().copied().max().unwrap_or(0) });
        }
    }
    Ok(out)
}

/// Open an existing database without writing to it: immutable when it has
/// no write-ahead log (nothing is created next to it), else read-write
/// without CREATE (a read-only connection cannot open a WAL database whose
/// `-shm` file is missing). Nothing is written through it.
fn open_for_reading(path: &Path) -> Result<Connection> {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let conn = if Path::new(&wal).exists() {
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)
    } else {
        Connection::open_with_flags(
            format!("file:{}?immutable=1", url_path(path)),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
    }
    .with_context(|| format!("opening {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(10))?;
    Ok(conn)
}

/// `path` for a `file:` URI: `%`, `?` and `#` are escaped.
fn url_path(path: &Path) -> String {
    let mut out = String::new();
    for c in path.to_string_lossy().chars() {
        match c {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3f"),
            '#' => out.push_str("%23"),
            c => out.push(c),
        }
    }
    out
}

/// The versions in the ledger and in the unfinished-steps table
/// (`migrate::ATTEMPTS_TABLE`) of the database at `path`; a table that does
/// not exist holds none.
fn recorded_versions(path: &Path) -> Result<Vec<i64>> {
    let conn = open_for_reading(path)?;
    let mut out = Vec::new();
    for table in ["schema_migrations", core::migrate::ATTEMPTS_TABLE] {
        if !has_table(&conn, table).with_context(|| format!("reading the table list of {}", path.display()))? {
            continue;
        }
        let mut stmt = conn.prepare(&format!("SELECT version FROM {table}"))?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        for v in rows {
            out.push(v.with_context(|| format!("reading {table} of {}", path.display()))?);
        }
    }
    Ok(out)
}

fn has_table(conn: &Connection, table: &str) -> rusqlite::Result<bool> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)", [table], |r| r.get(0))
}

/// The ledger of the database at `path` in order (empty when the file does
/// not exist).
fn ledger(path: &Path) -> Result<Vec<i64>> {
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    let conn = open_for_reading(path)?;
    if !has_table(&conn, "schema_migrations")? {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare("SELECT version FROM schema_migrations ORDER BY version")?;
    let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<i64>>>()?)
}

/// Copy each database of `changes` into `dir` (created, owner-only) as
/// `<dir>/<file name>` with `VACUUM INTO`: one read transaction, so the
/// copy is consistent while other processes write. Each copy is checked
/// with `PRAGMA quick_check` and made owner-only. `dir` must not exist or
/// be empty.
pub fn copy(root: &Path, changes: &[Pending], dir: &Path) -> Result<Vec<(&'static str, PathBuf)>> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if dir.exists() {
        ensure!(dir.read_dir()?.next().is_none(), "{} exists and is not empty", dir.display());
    } else {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut out = Vec::new();
    for change in changes {
        let src = root.join(change.schema.db);
        let name = src.file_name().context("a database path without a file name")?;
        let dest = dir.join(name);
        ensure!(!dest.exists(), "{} already exists", dest.display());
        let conn = open_for_reading(&src)?;
        conn.execute("VACUUM INTO ?1", [dest.to_string_lossy().as_ref()])
            .with_context(|| format!("copying {} to {}", src.display(), dest.display()))?;
        drop(conn);
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o600))?;
        let copy = Connection::open_with_flags(&dest, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        let check: String = copy.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        ensure!(check == "ok", "the copy {} fails quick_check: {check}", dest.display());
        out.push((change.schema.db, dest));
    }
    Ok(out)
}

async fn migrate(root: &Path) -> Result<()> {
    let mut failures = 0;
    macro_rules! store {
        ($schema:path, $open:expr) => {
            failures += usize::from(!migrate_one(root, &$schema, $open).await);
        };
    }
    store!(core::agent_msg::SCHEMA, core::agent_msg::log_db(root));
    // With the list on another machine (ADR-051), the local file is not
    // opened, created or migrated; settings that cannot be read fail the
    // run, as the mode is then unknown.
    match core::attention::remote::Remote::for_workspace(root) {
        Ok(Some(_)) => println!(
            "{} - -> - the list is on another machine ([needs_me] mode = \"remote\"); not opened",
            core::attention::SCHEMA.db
        ),
        Ok(None) => {
            store!(core::attention::SCHEMA, core::attention::open(root));
        }
        Err(e) => {
            eprintln!("{} - the needs_me settings cannot be read: {e:#}", core::attention::SCHEMA.db);
            failures += 1;
        }
    }
    store!(
        core::backup_offsite::SCHEMA,
        core::backup_offsite::open(root)
    );
    store!(core::chore_state::SCHEMA, core::chore_state::open(root));
    store!(
        core::chore_state::MACHINE_SCHEMA,
        core::chore_state::open_machine(root)
    );
    store!(core::tasks::SCHEMA, core::tasks::open(root));
    store!(core::vault::check::SCHEMA, core::vault::check::open(root));
    store!(core::vault::index::SCHEMA, async {
        Ok(core::vault::index::Writer::open(root).await?.pool().clone())
    });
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

    /// `pending` lists only a database whose ledger lacks one of this
    /// build's versions; `copy` writes a checked, owner-only copy of it
    /// that holds the data as it was; a database with a version this build
    /// does not know is refused.
    #[tokio::test]
    async fn pending_lists_only_databases_this_build_changes_and_copy_keeps_them() {
        use std::os::unix::fs::PermissionsExt;
        core::migrate::install_registry(crate::schemas::ALL);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir(root.join("memory")).unwrap();
        assert!(pending(root, crate::schemas::ALL).unwrap().is_empty(), "no database exists yet");
        migrate(root).await.unwrap();
        assert!(pending(root, crate::schemas::ALL).unwrap().is_empty(), "every database is current");

        // tasks.db as an older build left it: its last migration not applied.
        let tasks = root.join(core::tasks::TASKS_DB_PATH);
        let last = *core::tasks::SCHEMA.versions().last().unwrap();
        {
            let c = Connection::open(&tasks).unwrap();
            c.execute("DELETE FROM schema_migrations WHERE version = ?1", [last]).unwrap();
            c.execute_batch("CREATE TABLE copy_marker (x TEXT); INSERT INTO copy_marker VALUES ('before');").unwrap();
        }
        let changes = pending(root, crate::schemas::ALL).unwrap();
        assert_eq!(changes.iter().map(|p| p.schema.db).collect::<Vec<_>>(), vec![core::tasks::SCHEMA.db]);
        assert_eq!(changes[0].current, core::tasks::SCHEMA.versions().iter().copied().filter(|v| *v != last).max().unwrap());

        let dir = root.join("memory/backups/pre-install-test");
        let copied = copy(root, &changes, &dir).unwrap();
        assert_eq!(copied.len(), 1);
        let dest = &copied[0].1;
        assert_eq!(dest, &dir.join("tasks.db"));
        assert_eq!(std::fs::metadata(dest).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        let c = Connection::open(dest).unwrap();
        let marker: String = c.query_row("SELECT x FROM copy_marker", [], |r| r.get(0)).unwrap();
        assert_eq!(marker, "before");
        assert!(!c.query_row("SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)", [last], |r| r.get::<_, bool>(0)).unwrap());
        drop(c);
        assert!(copy(root, &changes, &dir).is_err(), "a folder with copies is not written twice");

        // A version this build does not know: refused.
        Connection::open(&tasks).unwrap().execute("INSERT INTO schema_migrations VALUES (?1, 'newer', 'now')", [last + 100]).unwrap();
        let e = pending(root, crate::schemas::ALL).err().expect("a newer database is refused");
        assert!(format!("{e:#}").contains("does not know"), "{e:#}");
    }

    #[tokio::test]
    async fn retired_databases_are_left_untouched() {
        core::migrate::install_registry(crate::schemas::ALL);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir(root.join("memory")).unwrap();
        for db in ["memory/intake.db", "memory/work.db", "memory/news.db", "memory/session_index.db", "memory/chat.db", "memory/usage.db"] {
            std::fs::write(root.join(db), b"archived data").unwrap();
        }
        migrate(root).await.unwrap();
        for db in ["memory/intake.db", "memory/work.db", "memory/news.db", "memory/session_index.db", "memory/chat.db", "memory/usage.db"] {
            assert_eq!(std::fs::read(root.join(db)).unwrap(), b"archived data");
        }
    }

    /// ADR-052 round 14 removed the inbox sweep and its store. An install
    /// that still has `memory/gmail.db` with the ledger the last build with
    /// the sweep wrote: `pending` does not list it, `migrate` runs without an
    /// error, and the file is left as it was.
    #[tokio::test]
    async fn the_removed_inbox_sweep_store_is_left_in_place() {
        core::migrate::install_registry(crate::schemas::ALL);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir(root.join("memory")).unwrap();
        let path = root.join("memory/gmail.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL);
                 INSERT INTO schema_migrations VALUES (1, 'baseline-adr007', '2026-12-01T05:00:00+00:00');
                 CREATE TABLE killlist_senders (email TEXT PRIMARY KEY, added_at TEXT NOT NULL, reason TEXT, added_by TEXT);
                 INSERT INTO killlist_senders VALUES ('sender-1', '2026-12-01T05:00:00+00:00', NULL, 'manual');",
            )
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(pending(root, crate::schemas::ALL).unwrap().is_empty(), "no database exists that this build changes");
        migrate(root).await.unwrap();
        assert!(pending(root, crate::schemas::ALL).unwrap().is_empty(), "every registered database is current");
        assert_eq!(std::fs::read(&path).unwrap(), before, "gmail.db is unchanged");
        for side in ["-wal", "-shm", "-journal"] {
            assert!(!root.join(format!("memory/gmail.db{side}")).exists(), "{side}");
        }
    }

    /// ADR-052 fourteenth round, second part: `memory/usage.db` as an older
    /// build left it (a real database with its own ledger, whose versions
    /// this build does not know, and its journal files) is not a store of
    /// this build. `migrate`, `pending` and `copy` run without an error and
    /// leave the files as they were; nothing is copied.
    #[tokio::test]
    async fn a_usage_db_left_by_an_older_build_is_not_a_store() {
        core::migrate::install_registry(crate::schemas::ALL);
        assert!(crate::schemas::ALL.iter().all(|s| s.db != "memory/usage.db"));
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir(root.join("memory")).unwrap();
        let usage = root.join("memory/usage.db");
        {
            let c = Connection::open(&usage).unwrap();
            c.execute_batch(
                "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL);
                 INSERT INTO schema_migrations VALUES (1, 'usage', 'then'), (2, 'limit readings', 'then'), (900, 'newer', 'then');
                 CREATE TABLE usage_rows (key TEXT PRIMARY KEY, tokens INTEGER);
                 INSERT INTO usage_rows VALUES ('a', 1);",
            )
            .unwrap();
        }
        std::fs::write(root.join("memory/usage.db-wal"), b"").unwrap();
        std::fs::write(root.join("memory/usage.db-shm"), b"shm").unwrap();
        let files = ["memory/usage.db", "memory/usage.db-wal", "memory/usage.db-shm"];
        let before: Vec<Vec<u8>> = files.iter().map(|f| std::fs::read(root.join(f)).unwrap()).collect();

        migrate(root).await.unwrap();
        let changes = pending(root, crate::schemas::ALL).unwrap();
        assert!(changes.is_empty(), "every store is current and usage.db is not listed");
        let dir = root.join("memory/backups/pre-install-test");
        assert!(copy(root, &changes, &dir).unwrap().is_empty());
        assert!(!dir.exists() || std::fs::read_dir(&dir).unwrap().next().is_none(), "nothing is copied");

        let after: Vec<Vec<u8>> = files.iter().map(|f| std::fs::read(root.join(f)).unwrap()).collect();
        assert_eq!(after, before, "usage.db and its journal files are unchanged");
    }
}
