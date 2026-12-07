//! The standalone program `needs-me` that holds the list on the homelab
//! (ADR-051, "One list on the homelab"). It needs no Nucleus workspace: the
//! database comes from `--db`, `NEEDS_ME_DB` or `database` in the
//! configuration file next to the program.
use super::{execute, stdin_text, Command, Env, OpRequest};
use crate::attention::pending::{self, SyncDir};
use crate::attention::remote::{ReadRequest, Reply};
use crate::attention::{self, backup, handover, ops, series, snapshot};
use anyhow::{bail, ensure, Context, Result};
use chrono::{TimeDelta, Utc};
use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use std::{ffi::OsString, path::Path, path::PathBuf};

#[derive(Parser)]
#[command(name = "needs-me", about = "The operator's list of things to do; JSON output")]
struct Standalone {
    /// The database. Default: NEEDS_ME_DB, else `database` of the
    /// configuration file.
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    /// The configuration file. Default: NEEDS_ME_CONFIG, else
    /// `needs-me.toml` next to this program. A file named here or in
    /// NEEDS_ME_CONFIG must exist.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Print one JSON reply (status `ok`, `refused` or `error`, and the
    /// result) and exit 0. Used by `nucleus needs-me` on the Mac.
    #[arg(long, global = true, hide = true)]
    envelope: bool,
    /// The operation id of a change (made by the Mac). The change and the
    /// operation are recorded in one transaction; the same id again returns
    /// the stored result.
    #[arg(long, global = true, hide = true)]
    op_id: Option<String>,
    /// When the operation was requested (RFC 3339).
    #[arg(long, global = true, hide = true)]
    requested_at: Option<String>,
    #[command(subcommand)]
    command: Top,
}

#[derive(Subcommand)]
enum Top {
    #[command(flatten)]
    Shared(Command),
    /// Create the database. Every other command refuses a database file
    /// that does not exist, so a mistyped path does not make a new list.
    Init,
    /// The pending folder, the snapshot and the backups.
    Sync {
        #[command(subcommand)]
        command: SyncCommand,
    },
    /// Problems for the agents to report: files that could not be applied
    /// and files that waited too long.
    Problems {
        #[command(subcommand)]
        command: ProblemsCommand,
    },
    /// What the list knows about operation ids (used by the Mac).
    #[command(hide = true)]
    Op {
        #[command(subcommand)]
        command: OpCommand,
    },
    /// Replace the list with a backup copy, after saving the current state.
    /// Run it with --dry-run first: the dry run does the whole restore and
    /// rolls it back, and reports the tasks it would remove. The real run
    /// needs --confirm with the same copy.
    Restore {
        /// The copy, usually `backups/attention-<time>.db`.
        #[arg(long)]
        from: PathBuf,
        /// Check everything the restore does, change nothing.
        #[arg(long)]
        dry_run: bool,
        /// The same copy again, to confirm that every row of the list is
        /// replaced. Required without --dry-run.
        #[arg(long)]
        confirm: Option<PathBuf>,
        /// Run although the homelab job is running.
        #[arg(long)]
        while_job_runs: bool,
    },
    /// Print the digest of every table of a database file (rows read in
    /// one transaction, hashed with SHA-256). Reads only; no migration.
    /// Exits non-zero on any SQLite error. Used to compare two copies.
    Digest {
        /// The file to read (default: the configured database).
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Compare a database file with a reference copy, table by table, over
    /// the reference's tables and columns (a later migration's new columns
    /// are left out). Reads only. Exits non-zero when anything differs.
    Compare {
        /// The reference copy.
        #[arg(long)]
        to: PathBuf,
        /// The file to compare (default: the configured database).
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Copy a list for a move: take its write lock (fails while a writer
    /// runs), write a consistent copy to a new file, check that the copy's
    /// tables equal the list's under the lock, and with --hand-over mark
    /// the list as handed over in the same transaction, so every later
    /// change to it is refused. Works on any list file (also the Mac's
    /// `memory/attention.db`); never migrates it.
    Export {
        /// The list to copy (default: the configured database).
        #[arg(long)]
        from: Option<PathBuf>,
        /// The new file; must not exist.
        #[arg(long)]
        to: PathBuf,
        /// Mark the list as handed over, with this note.
        #[arg(long)]
        hand_over: Option<String>,
    },
}

#[derive(Subcommand)]
enum OpCommand {
    /// The outcome of each id, without writing (`unknown` when there is no
    /// record).
    Status { ids: Vec<String> },
    /// The outcome of each id; an id without a record is recorded as given
    /// up, so it is not applied if it arrives later.
    Resolve { ids: Vec<String> },
}

#[derive(Subcommand)]
enum SyncCommand {
    /// Apply the pending files once.
    Apply,
    /// Publish the snapshot if it is needed.
    Snapshot,
    /// Write a backup copy now and delete copies beyond the kept ones.
    Backup,
    /// Run until stopped: apply pending files every --interval seconds,
    /// file due recurring tasks every minute, publish the snapshot when it
    /// is needed (checked every --snapshot-every seconds), and write a
    /// backup copy every `backup_every_minutes`. Stops when the list was
    /// handed over.
    Run {
        #[arg(long, default_value_t = 10)]
        interval: u64,
        #[arg(long, default_value_t = 30)]
        snapshot_every: u64,
    },
}

#[derive(Subcommand)]
enum ProblemsCommand {
    /// Problems not reported yet (all with --all).
    List {
        #[arg(long)]
        all: bool,
    },
    /// Mark a problem as reported to the operator.
    Ack { id: String },
}

/// `needs-me.toml`. Relative paths are relative to the file's folder.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Config {
    database: Option<PathBuf>,
    /// IANA time zone for recurring series and dates (default NUCLEUS_TZ,
    /// then TZ, then UTC).
    time_zone: Option<String>,
    /// The hidden sync folder of the vault, for the sync commands.
    sync_dir: Option<PathBuf>,
    /// Hours an add with an unknown category is retried (24).
    category_wait_hours: Option<i64>,
    /// The snapshot is published again when older than this (60).
    snapshot_max_age_minutes: Option<i64>,
    /// The backup folder (default `backups/` next to the database).
    backup_dir: Option<PathBuf>,
    /// Minutes between backup copies (60).
    backup_every_minutes: Option<i64>,
    /// The newest copies kept (48; at least 1).
    backup_hourly_keep: Option<usize>,
    /// Days whose newest copy is kept (30).
    backup_daily_keep: Option<usize>,
}

fn load_config(explicit: Option<PathBuf>) -> Result<(Config, PathBuf)> {
    let named = explicit.or_else(|| std::env::var_os("NEEDS_ME_CONFIG").map(PathBuf::from));
    let required = named.is_some();
    let path = match named {
        Some(path) => path,
        None => {
            let exe = std::env::current_exe()?;
            let exe = exe.canonicalize().unwrap_or(exe);
            exe.with_file_name("needs-me.toml")
        }
    };
    let base = path.parent().map(PathBuf::from).unwrap_or_default();
    let config: Config = match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => Config::default(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    ensure!(
        config.backup_hourly_keep.is_none_or(|n| n >= 1),
        "backup_hourly_keep must be at least 1 in {}",
        path.display()
    );
    Ok((config, base))
}

pub async fn run_standalone(args: Vec<OsString>) -> Result<()> {
    let cli = Standalone::parse_from(args);
    if !cli.envelope {
        let value = run_command(cli, &mut Reply::default()).await?;
        if !value.is_null() {
            println!("{}", serde_json::to_string(&value)?);
        }
        return Ok(());
    }
    let mut reply = Reply { needs_me_reply: 1, ..Default::default() };
    match run_command(cli, &mut reply).await {
        Ok(value) => {
            reply.status = "ok".into();
            reply.result = value;
        }
        Err(e) => {
            let kind = attention::refusal_kind(&e);
            reply.status = if kind.is_some() { "refused" } else { "error" }.into();
            reply.refusal = kind.map(str::to_owned);
            reply.error = Some(format!("{e:#}"));
            reply.op_id = None;
        }
    }
    println!("{}", serde_json::to_string(&reply)?);
    Ok(())
}

async fn digest_file(path: &Path) -> Result<Value> {
    anyhow::ensure!(path.is_file(), "no file at {}", path.display());
    let db = crate::db::open_for_reading(path).await?;
    let result = snapshot::digest(&db, None).await;
    db.close().await;
    Ok(serde_json::to_value(result?)?)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

async fn run_command(cli: Standalone, reply: &mut Reply) -> Result<Value> {
    let (config, base) = load_config(cli.config)?;
    let resolve = |path: PathBuf| if path.is_absolute() { path } else { base.join(path) };
    let db_path = cli
        .db
        .or_else(|| std::env::var_os("NEEDS_ME_DB").map(PathBuf::from))
        .or(config.database.clone().map(resolve));
    let need_db = || db_path.clone().context("name the database with --db, NEEDS_ME_DB or `database` in needs-me.toml");
    // Commands on files: no database is opened, nothing is migrated.
    match &cli.command {
        Top::Digest { file } => return digest_file(&file.clone().map_or_else(need_db, Ok)?).await,
        Top::Compare { to, file } => {
            let ledger = file.clone().map_or_else(need_db, Ok)?;
            let found = handover::compare(&ledger, to).await?;
            ensure!(found.same, "the tables {:?} differ between {} and {}", found.different, ledger.display(), to.display());
            return Ok(serde_json::to_value(found)?);
        }
        Top::Export { from, to, hand_over } => {
            let source = from.clone().map_or_else(need_db, Ok)?;
            return Ok(serde_json::to_value(handover::export(&source, to, hand_over.as_deref()).await?)?);
        }
        _ => {}
    }
    let db_path = need_db()?;
    let zone = match &config.time_zone {
        Some(name) => name.parse::<chrono_tz::Tz>().map_err(|e| anyhow::anyhow!("time_zone: {e}"))?,
        None => crate::claude_session::nucleus_tz(),
    };
    let sync_dir = || {
        config
            .sync_dir
            .clone()
            .map(resolve)
            .map(SyncDir::new)
            .context("`sync_dir` is not set in needs-me.toml")
    };
    let settings = pending::Settings {
        category_wait: config.category_wait_hours.map_or(pending::Settings::default().category_wait, TimeDelta::hours),
    };
    let max_age = TimeDelta::minutes(config.snapshot_max_age_minutes.unwrap_or(60).max(1));
    let backups = config.backup_dir.clone().map(resolve).unwrap_or_else(|| backup::backup_dir(&db_path));
    if let Top::Restore { from, dry_run, confirm, while_job_runs } = &cli.command {
        if !dry_run {
            match confirm {
                Some(named) if same_file(named, from) => {}
                Some(named) => bail!(
                    "--confirm names {} and --from names {}; they must be the same copy",
                    named.display(),
                    from.display()
                ),
                None => bail!(
                    "a restore replaces every row of the list. Check it with --dry-run first, then run it with --confirm {}",
                    from.display()
                ),
            }
        }
        // A restore never migrates the list; it refuses a list whose
        // versions differ from this program's.
        let db = attention::open_file_unmigrated(&db_path, false)
            .await
            .with_context(|| format!("opening the list {}", db_path.display()))?;
        let result = backup::restore(&db, &db_path, from, &backups, *dry_run, *while_job_runs).await;
        db.close().await;
        return Ok(serde_json::to_value(result?)?);
    }
    let db = attention::open_file(&db_path, matches!(cli.command, Top::Init))
        .await
        .with_context(|| format!("opening the list {}", db_path.display()))?;
    let op = match (&cli.op_id, &cli.requested_at) {
        (Some(id), at) => {
            ops::check_id(id)?;
            let requested_at = match at {
                Some(text) => chrono::DateTime::parse_from_rfc3339(text)
                    .map_err(|e| attention::Refused(format!("--requested-at: {e}")))?
                    .to_utc(),
                None => Utc::now(),
            };
            Some(OpRequest { id: id.clone(), requested_at })
        }
        (None, Some(_)) => bail!("--requested-at needs --op-id"),
        (None, None) => None,
    };
    // After the command the write-ahead log is moved into the database file
    // and the pool is closed, so a copy of the file alone is complete.
    let result: Result<Value> = async { Ok(match cli.command {
        Top::Init => json!({"database": db_path.display().to_string()}),
        Top::Digest { .. } | Top::Compare { .. } | Top::Export { .. } | Top::Restore { .. } => {
            unreachable!("handled above")
        }
        Top::Op { command } => match command {
            OpCommand::Status { ids } => serde_json::to_value(ops::resolve(&db, &ids, false).await?)?,
            OpCommand::Resolve { ids } => serde_json::to_value(ops::resolve(&db, &ids, true).await?)?,
        },
        Top::Shared(command) => {
            if let Some(read) = command.as_read() {
                ensure!(op.is_none(), "a read takes no operation id");
                if cli.envelope {
                    let text = stdin_text()?;
                    let request: ReadRequest =
                        if text.trim().is_empty() { ReadRequest::default() } else { serde_json::from_str(&text)? };
                    // The answers about unconfirmed changes first (a write),
                    // then the list and the applied pending ids in one read
                    // transaction, so a pending add that commits meanwhile is
                    // in both or in neither.
                    reply.resolved = ops::resolve(&db, &request.resolve_ids, true).await?;
                    let mut conn = db.acquire().await?;
                    sqlx::query("BEGIN").execute(&mut *conn).await?;
                    let result = async {
                        let applied = ops::applied_among(&mut conn, &request.pending_ids).await?;
                        let value = read.run_in(&mut conn).await?;
                        Ok::<_, anyhow::Error>((applied, value))
                    }
                    .await;
                    let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                    let (applied, value) = result?;
                    reply.applied_ids = applied;
                    return Ok(value);
                }
                return read.run(&db).await;
            }
            reply.op_id = op.as_ref().map(|op| op.id.clone());
            let stdin = if command.takes_stdin() { stdin_text()? } else { String::new() };
            execute(&db, command, &stdin, &Env { zone, join_repeats: true, op }).await?
        }
        Top::Sync { command } => match command {
            SyncCommand::Apply => serde_json::to_value(pending::apply_pass(&db, &sync_dir()?, Utc::now(), &settings).await?)?,
            SyncCommand::Snapshot => json!({"published": snapshot::publish(&db, &sync_dir()?, Utc::now(), max_age).await?}),
            SyncCommand::Backup => {
                let written = backup::write_backup(&db, &backups, Utc::now()).await?;
                let deleted = backup::prune(&backups, config.backup_hourly_keep.unwrap_or(48), config.backup_daily_keep.unwrap_or(30))?;
                json!({"written": written.display().to_string(), "deleted": deleted.len()})
            }
            SyncCommand::Run { interval, snapshot_every } => {
                let Some(lock) = backup::try_job_lock(&db_path)? else {
                    bail!("another job or a restore holds {}", backup::job_lock_path(&db_path).display());
                };
                let job = Job {
                    db_path: db_path.clone(),
                    dir: sync_dir()?,
                    zone,
                    interval: std::time::Duration::from_secs(interval.max(1)),
                    snapshot_every: std::time::Duration::from_secs(snapshot_every.max(1)),
                    settings,
                    max_age,
                    backups,
                    backup_every: TimeDelta::minutes(config.backup_every_minutes.unwrap_or(60).max(1)),
                    hourly_keep: config.backup_hourly_keep.unwrap_or(48),
                    daily_keep: config.backup_daily_keep.unwrap_or(30),
                };
                let stopped = job.run(&db).await;
                drop(lock);
                stopped?;
                Value::Null
            }
        },
        Top::Problems { command } => match command {
            ProblemsCommand::List { all } => serde_json::to_value(pending::problems(&db, all).await?)?,
            ProblemsCommand::Ack { id } => json!({"acknowledged": pending::ack(&db, &id, Utc::now()).await?}),
        },
    }) }
    .await;
    // Best effort: another process that reads the list at this moment can
    // keep part of the log; the move procedures copy with `export`, never
    // with `cp`.
    let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&db).await;
    db.close().await;
    result
}

/// The homelab job: one process that applies pending files, files due
/// recurring tasks, publishes the snapshot and writes backup copies. One
/// JSON line per step that did something, on stdout; errors on stderr.
struct Job {
    db_path: PathBuf,
    dir: SyncDir,
    zone: chrono_tz::Tz,
    interval: std::time::Duration,
    snapshot_every: std::time::Duration,
    settings: pending::Settings,
    max_age: TimeDelta,
    backups: PathBuf,
    backup_every: TimeDelta,
    hourly_keep: usize,
    daily_keep: usize,
}

impl Job {
    /// Runs until the list is handed over (then returns the reason as an
    /// error, so the service manager shows that it stopped).
    async fn run(&self, db: &sqlx::SqlitePool) -> Result<()> {
        println!(
            "{}",
            json!({"at": Utc::now(), "started": {"sync_dir": self.dir.root, "backups": self.backups,
                "backup_every_minutes": self.backup_every.num_minutes(), "hourly_keep": self.hourly_keep,
                "daily_keep": self.daily_keep}})
        );
        let minute = std::time::Duration::from_secs(60);
        let mut last_series: Option<std::time::Instant> = None;
        let mut last_snapshot: Option<std::time::Instant> = None;
        loop {
            if let Err(e) = handover::check_file(&self.db_path).await {
                if e.is::<handover::HandedOver>() {
                    println!("{}", json!({"at": Utc::now(), "stopped": format!("{e:#}")}));
                    return Err(e);
                }
                eprintln!("{} reading the hand-over mark failed: {e:#}", Utc::now());
            }
            let now = Utc::now();
            match pending::apply_pass(db, &self.dir, now, &self.settings).await {
                Ok(report) if !report.is_empty() => println!("{}", json!({"at": now, "pending": report})),
                Ok(_) => {}
                Err(e) => eprintln!("{now} applying pending files failed: {e:#}"),
            }
            if last_series.is_none_or(|at| at.elapsed() >= minute) {
                last_series = Some(std::time::Instant::now());
                match series::materialize(db, now, self.zone).await {
                    Ok(pass) if !pass.filed.is_empty() || !pass.failed.is_empty() => {
                        println!("{}", json!({"at": now, "materialize": pass}));
                    }
                    Ok(_) => {}
                    Err(e) => eprintln!("{now} recurring series pass failed: {e:#}"),
                }
            }
            if last_snapshot.is_none_or(|at| at.elapsed() >= self.snapshot_every) {
                last_snapshot = Some(std::time::Instant::now());
                match snapshot::publish(db, &self.dir, now, self.max_age).await {
                    Ok(Some(info)) => println!("{}", json!({"at": now, "snapshot": info})),
                    Ok(None) => {}
                    Err(e) => eprintln!("{now} publishing the snapshot failed: {e:#}"),
                }
            }
            match backup::due(&self.backups, now, self.backup_every) {
                Ok(true) => match backup::write_backup(db, &self.backups, now).await {
                    Ok(path) => {
                        let deleted = backup::prune(&self.backups, self.hourly_keep, self.daily_keep)
                            .map(|d| d.len())
                            .unwrap_or_else(|e| {
                                eprintln!("{now} deleting old backup copies failed: {e:#}");
                                0
                            });
                        println!("{}", json!({"at": now, "backup": path, "deleted": deleted}));
                    }
                    Err(e) => eprintln!("{now} writing the backup copy failed: {e:#}"),
                },
                Ok(false) => {}
                Err(e) => eprintln!("{now} reading the backup folder failed: {e:#}"),
            }
            std::io::Write::flush(&mut std::io::stdout()).ok();
            tokio::time::sleep(self.interval).await;
        }
    }
}
