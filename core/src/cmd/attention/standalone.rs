//! The standalone program `needs-me` that holds the list on the homelab
//! (ADR-051, "One list on the homelab"). It needs no Nucleus workspace: the
//! database comes from `--db`, `NEEDS_ME_DB` or `database` in the
//! configuration file next to the program.
use super::{execute, stdin_text, Command};
use crate::attention::pending::{self, SyncDir};
use crate::attention::remote::{ReadRequest, Reply};
use crate::attention::{self, backup, series, snapshot};
use anyhow::{bail, Context, Result};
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
    /// Replace the list with a backup copy, after saving the current state.
    Restore {
        /// The copy, usually `backups/attention-<time>.db`.
        #[arg(long)]
        from: PathBuf,
        /// Only check the copy and print the counts of both.
        #[arg(long)]
        dry_run: bool,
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
    /// backup copy every `backup_every_minutes`.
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
    /// The newest copies kept (48).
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
    let config = match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => Config::default(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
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
            reply.status = if attention::is_refusal(&e) { "refused" } else { "error" }.into();
            reply.error = Some(format!("{e:#}"));
            reply.change_id = None;
        }
    }
    println!("{}", serde_json::to_string(&reply)?);
    Ok(())
}

async fn digest_file(path: &Path) -> Result<Value> {
    anyhow::ensure!(path.is_file(), "no file at {}", path.display());
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let db = if Path::new(&wal).exists() {
        sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new().filename(path).read_only(true).create_if_missing(false),
            )
            .await?
    } else {
        crate::db::open_immutable(path).await?
    };
    let result = snapshot::digest(&db, None).await;
    db.close().await;
    Ok(serde_json::to_value(result?)?)
}

async fn run_command(cli: Standalone, reply: &mut Reply) -> Result<Value> {
    let (config, base) = load_config(cli.config)?;
    let resolve = |path: PathBuf| if path.is_absolute() { path } else { base.join(path) };
    let db_path = cli
        .db
        .or_else(|| std::env::var_os("NEEDS_ME_DB").map(PathBuf::from))
        .or(config.database.clone().map(resolve))
        .context("name the database with --db, NEEDS_ME_DB or `database` in needs-me.toml")?;
    if let Top::Digest { file } = &cli.command {
        return digest_file(file.as_deref().unwrap_or(&db_path)).await;
    }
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
    let db = attention::open_file(&db_path, matches!(cli.command, Top::Init))
        .await
        .with_context(|| format!("opening the list {}", db_path.display()))?;
    Ok(match cli.command {
        Top::Init => json!({"database": db_path.display().to_string()}),
        Top::Digest { .. } => unreachable!("handled above"),
        Top::Shared(command) => {
            if cli.envelope && command.as_read().is_some() {
                let text = stdin_text()?;
                let request: ReadRequest =
                    if text.trim().is_empty() { ReadRequest::default() } else { serde_json::from_str(&text)? };
                reply.applied_ids = pending::applied_among(&db, &request.pending_ids).await?;
            }
            if let Command::Add { change_id: Some(id), .. } = &command {
                reply.change_id = Some(id.clone());
            }
            let stdin = if command.takes_stdin() { stdin_text()? } else { String::new() };
            execute(&db, command, &stdin, zone).await?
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
                job.run(&db).await;
                drop(lock);
                Value::Null
            }
        },
        Top::Problems { command } => match command {
            ProblemsCommand::List { all } => serde_json::to_value(pending::problems(&db, all).await?)?,
            ProblemsCommand::Ack { id } => json!({"acknowledged": pending::ack(&db, &id, Utc::now()).await?}),
        },
        Top::Restore { from, dry_run, while_job_runs } => serde_json::to_value(
            backup::restore(&db, &db_path, &from, &backups, dry_run, while_job_runs).await?,
        )?,
    })
}

/// The homelab job: one process that applies pending files, files due
/// recurring tasks, publishes the snapshot and writes backup copies. One
/// JSON line per step that did something, on stdout; errors on stderr.
struct Job {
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
    async fn run(&self, db: &sqlx::SqlitePool) {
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
