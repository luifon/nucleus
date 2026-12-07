//! The standalone program `needs-me` that holds the list on the homelab
//! (ADR-051, "One list on the homelab"). It needs no Nucleus workspace: the
//! database comes from `--db`, `NEEDS_ME_DB` or `database` in the
//! configuration file next to the program.
use super::{execute, stdin_text, Command, Env, OpRequest};
use crate::attention::remote::Reply;
use crate::attention::snapshot::SyncDir;
use crate::attention::{self, backup, notes, ops, problems, series, snapshot, transfer};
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
    /// operation are recorded in one transaction; the same id with the same
    /// content again returns the stored result.
    #[arg(long, global = true, hide = true)]
    op_id: Option<String>,
    /// When the operation was requested (RFC 3339); recorded with it.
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
    /// The snapshot, the backups and the job that runs them.
    Sync {
        #[command(subcommand)]
        command: SyncCommand,
    },
    /// The offline notes in the vault's notes folder (`notes_dir`), for the
    /// filing job's session.
    Note {
        #[command(subcommand)]
        command: NoteCommand,
    },
    /// Problems for the agents to report: notes that could not be read as
    /// tasks and failed runs of the filing job.
    Problems {
        #[command(subcommand)]
        command: ProblemsCommand,
    },
    /// What the list knows about an operation id (used by the Mac after a
    /// lost reply). Writes nothing.
    #[command(hide = true)]
    Op {
        #[command(subcommand)]
        command: OpCommand,
    },
    /// Replace the list with a backup copy, after saving the current state.
    /// Run it with --dry-run first: the dry run does the whole restore and
    /// rolls it back, and reports the tasks it would remove and the copy's
    /// SHA-256. The real run needs --confirm with that SHA-256: a copy whose
    /// bytes changed after the dry run is refused. The records of operations
    /// and problems are kept.
    Restore {
        /// The copy, usually `backups/attention-<time>.db`.
        #[arg(long)]
        from: PathBuf,
        /// Check everything the restore does, change nothing.
        #[arg(long)]
        dry_run: bool,
        /// The SHA-256 the dry run reported for the copy, to confirm that
        /// every row of the list is replaced with these bytes. Required
        /// without --dry-run.
        #[arg(long)]
        confirm: Option<String>,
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
    /// runs), write a consistent copy to a new file, and check that the
    /// copy's tables equal the list's under the lock. The list itself is
    /// not changed. Works on any list file (also the Mac's
    /// `memory/attention.db`); never migrates it.
    Export {
        /// The list to copy (default: the configured database).
        #[arg(long)]
        from: Option<PathBuf>,
        /// The new file; must not exist.
        #[arg(long)]
        to: PathBuf,
        /// For a move: still holding the lock, move the list's files (the
        /// database, `-wal`, `-shm`) into this existing folder on the same
        /// file system, and make a folder at the list's path, so no program
        /// can open or recreate the list there.
        #[arg(long)]
        retire_source: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum OpCommand {
    /// The outcome of the id: `applied` with the stored result, or
    /// `unknown` when there is no record.
    Status { id: String },
}

#[derive(Subcommand)]
enum SyncCommand {
    /// Publish the snapshot if it is needed.
    Snapshot,
    /// Write a backup copy now and delete copies beyond the kept ones.
    Backup,
    /// Run until stopped: file due recurring tasks every minute, publish
    /// the snapshot when it is needed (checked every --snapshot-every
    /// seconds), write a backup copy every `backup_every_minutes`, and
    /// delete operation records older than 30 days once a day.
    Run {
        #[arg(long, default_value_t = 10)]
        interval: u64,
        #[arg(long, default_value_t = 30)]
        snapshot_every: u64,
    },
}

#[derive(Subcommand)]
enum NoteCommand {
    /// The notes to file now (not changed in the last --settle-secs), with
    /// the SHA-256 of each, the list's categories, the notes still settling,
    /// the conflict copies and the notes that are too large or have too long
    /// a name. Reads only.
    Waiting {
        #[arg(long, default_value_t = notes::SETTLE.as_secs())]
        settle_secs: u64,
    },
    /// The filing job's first step: finish an interrupted move, then copy
    /// every waiting note into `<work>/session/notes/note-<n>.md` and write
    /// `<work>/manifest.json` with the SHA-256 of each copy. Run only by the
    /// filing job, under its lock.
    Take {
        /// The filing job's working folder.
        #[arg(long)]
        work: PathBuf,
        #[arg(long, default_value_t = notes::SETTLE.as_secs())]
        settle_secs: u64,
    },
    /// The filing job's last step: check the session's answer
    /// `<work>/session/answer.json` against the manifest and the schema and
    /// file each note whose bytes still have the recorded SHA-256. An
    /// answer that is missing or fails the checks files nothing, is
    /// recorded as a `filing-job` problem and exits non-zero; so does a
    /// note whose filing failed.
    Apply {
        #[arg(long)]
        work: PathBuf,
    },
    /// File one note by hand: the tasks read from the note's bytes with the
    /// SHA-256 --sha256 (see `note waiting`). Nothing is filed when the note
    /// has other bytes now. The tasks are a JSON object `{"items":
    /// [{"category", "title", "named_category"?, "description"?, "due_at"?,
    /// "planned_at"?, "urgent"?, "source_url"?}, …]}` given with --items or
    /// on stdin. Do not run it while the filing job runs.
    File {
        /// The note's file name in the notes folder.
        name: String,
        /// The SHA-256 of the note's bytes the tasks were read from.
        #[arg(long)]
        sha256: String,
        /// The tasks (else read from stdin).
        #[arg(long)]
        items: Option<String>,
    },
    /// Record that a note cannot be read as tasks; the note stays.
    Problem {
        /// The note's file name in the notes folder.
        name: String,
        /// The SHA-256 of the note's bytes that were read.
        #[arg(long)]
        sha256: String,
        /// One or two sentences for the operator.
        #[arg(long)]
        reason: String,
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
    /// Record a problem (the filing job's script records its own failures
    /// here). Recorded once per kind and subject.
    Add {
        #[arg(long)]
        kind: String,
        #[arg(long)]
        subject: String,
        /// One or two sentences for the operator.
        #[arg(long)]
        detail: String,
    },
}

/// `needs-me.toml`. Relative paths are relative to the file's folder.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Config {
    database: Option<PathBuf>,
    /// IANA time zone for recurring series and dates (default NUCLEUS_TZ,
    /// then TZ, then UTC).
    time_zone: Option<String>,
    /// The hidden sync folder of the vault, for the snapshot.
    sync_dir: Option<PathBuf>,
    /// The vault's notes folder (`<vault>/0-Inbox/Needs-me`), for the note
    /// commands.
    notes_dir: Option<PathBuf>,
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
            let found = transfer::compare(&ledger, to).await?;
            ensure!(found.same, "the tables {:?} differ between {} and {}", found.different, ledger.display(), to.display());
            return Ok(serde_json::to_value(found)?);
        }
        Top::Export { from, to, retire_source } => {
            let source = from.clone().map_or_else(need_db, Ok)?;
            return Ok(serde_json::to_value(
                transfer::export_with_retire(&source, to, retire_source.as_deref()).await?,
            )?);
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
    let notes_dir = || config.notes_dir.clone().map(resolve).context("`notes_dir` is not set in needs-me.toml");
    let max_age = TimeDelta::minutes(config.snapshot_max_age_minutes.unwrap_or(60).max(1));
    let backups = config.backup_dir.clone().map(resolve).unwrap_or_else(|| backup::backup_dir(&db_path));
    if let Top::Restore { from, dry_run, confirm, while_job_runs } = &cli.command {
        let confirm = match (dry_run, confirm) {
            (true, _) => None,
            (false, Some(sha256)) if sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit()) => Some(sha256),
            (false, Some(other)) => bail!(
                "--confirm takes the SHA-256 that the dry run reported for the copy (64 hex digits), not {other:?}"
            ),
            (false, None) => bail!(
                "a restore replaces every row of the list. Check it with --dry-run --from {} first, then run it again with --confirm <the sha256 the dry run reported>",
                from.display()
            ),
        };
        // A restore never migrates the list; it refuses a list whose
        // versions differ from this program's.
        let db = attention::open_file_unmigrated(&db_path, false)
            .await
            .with_context(|| format!("opening the list {}", db_path.display()))?;
        let result = match confirm {
            Some(sha256) => backup::restore_confirmed(&db, &db_path, from, &backups, sha256, *while_job_runs).await,
            None => backup::restore(&db, &db_path, from, &backups, true, *while_job_runs).await,
        };
        db.close().await;
        return Ok(serde_json::to_value(result?)?);
    }
    let db = attention::open_file(&db_path, matches!(cli.command, Top::Init))
        .await
        .with_context(|| format!("opening the list {}", db_path.display()))?;
    let op = match (&cli.op_id, &cli.requested_at) {
        (Some(id), at) => {
            ops::check_id(id)?;
            // The time is recorded with the operation and is not part of
            // its identity, so a repeat without it is still recognised.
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
    let result: Result<Value> = async {
        Ok(match cli.command {
            Top::Init => json!({"database": db_path.display().to_string()}),
            Top::Digest { .. } | Top::Compare { .. } | Top::Export { .. } | Top::Restore { .. } => {
                unreachable!("handled above")
            }
            Top::Op { command: OpCommand::Status { id } } => ops::status(&db, &id).await?,
            Top::Shared(command) => {
                if let Some(read) = command.as_read() {
                    ensure!(op.is_none(), "a read takes no operation id");
                    return read.run(&db).await;
                }
                reply.op_id = op.as_ref().map(|op| op.id.clone());
                let stdin = if command.takes_stdin() { stdin_text()? } else { String::new() };
                execute(&db, command, &stdin, &Env { zone, op }).await?
            }
            Top::Sync { command } => match command {
                SyncCommand::Snapshot => {
                    json!({"published": snapshot::publish(&db, &sync_dir()?, Utc::now(), max_age).await?})
                }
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
            Top::Note { command } => match command {
                NoteCommand::Waiting { settle_secs } => serde_json::to_value(
                    notes::waiting(&db, &notes_dir()?, std::time::SystemTime::now(), std::time::Duration::from_secs(settle_secs))
                        .await?,
                )?,
                NoteCommand::Take { work, settle_secs } => serde_json::to_value(
                    notes::take(&db, &notes_dir()?, &work, Utc::now(), std::time::Duration::from_secs(settle_secs), zone)
                        .await?,
                )?,
                NoteCommand::Apply { work } => {
                    let now = Utc::now();
                    // A failed run is one problem record, made here, so the
                    // agents tell the operator once.
                    let record = |detail: String| {
                        let db = db.clone();
                        async move {
                            let subject = format!("apply {}", now.format("%Y-%m-%dT%H:%M:%SZ"));
                            if let Err(e) = problems::record(&db, "filing-job", &subject, json!({"detail": detail}), now).await {
                                eprintln!("recording the problem failed: {e:#}");
                            }
                        }
                    };
                    match notes::apply(&db, &notes_dir()?, &work, now, zone).await {
                        Ok(applied) => {
                            let failed = applied.failed;
                            let value = serde_json::to_value(&applied)?;
                            if failed > 0 {
                                let names: Vec<String> = applied
                                    .notes
                                    .iter()
                                    .filter(|n| n.outcome == "failed")
                                    .map(|n| format!("{} ({})", n.file, n.error.as_deref().unwrap_or("")))
                                    .collect();
                                record(format!(
                                    "The filing job could not file {failed} note(s): {}. They stay for the next run.",
                                    names.join("; ")
                                ))
                                .await;
                                // The result first, so the job's log has
                                // every note; then the failure.
                                println!("{}", serde_json::to_string(&value)?);
                                bail!("{failed} note(s) could not be filed; they stay for the next run");
                            }
                            value
                        }
                        Err(e) => {
                            record(format!("{e:#}. Nothing was filed; the notes stay for the next run.")).await;
                            return Err(e);
                        }
                    }
                }
                NoteCommand::File { name, sha256, items } => {
                    #[derive(serde::Deserialize)]
                    #[serde(deny_unknown_fields)]
                    struct Items {
                        items: Vec<notes::NoteItem>,
                    }
                    let text = match items {
                        Some(text) => text,
                        None => stdin_text()?,
                    };
                    let parsed: Items = serde_json::from_str(&text)
                        .map_err(|e| attention::Refused(format!("the tasks of the note: {e}")))?;
                    serde_json::to_value(notes::file(&db, &notes_dir()?, &name, &sha256, parsed.items, Utc::now(), zone).await?)?
                }
                NoteCommand::Problem { name, sha256, reason } => {
                    // `new: false`: the same text of this note was recorded before.
                    let new = notes::problem(&db, &notes_dir()?, &name, &sha256, &reason, Utc::now()).await?;
                    json!({"recorded": true, "new": new})
                }
            },
            Top::Problems { command } => match command {
                ProblemsCommand::List { all } => serde_json::to_value(problems::list(&db, all).await?)?,
                ProblemsCommand::Ack { id } => json!({"acknowledged": problems::ack(&db, &id, Utc::now()).await?}),
                ProblemsCommand::Add { kind, subject, detail } => json!({
                    "recorded": problems::record(&db, &kind, &subject, json!({"detail": detail}), Utc::now()).await?
                }),
            },
        })
    }
    .await;
    // Best effort: another process that reads the list at this moment can
    // keep part of the log; the move procedures copy with `export`, never
    // with `cp`.
    let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&db).await;
    db.close().await;
    result
}

/// The homelab job: one process that files due recurring tasks, publishes
/// the snapshot, writes backup copies and deletes old operation records.
/// One JSON line per step that did something, on stdout; errors on stderr.
struct Job {
    dir: SyncDir,
    zone: chrono_tz::Tz,
    interval: std::time::Duration,
    snapshot_every: std::time::Duration,
    max_age: TimeDelta,
    backups: PathBuf,
    backup_every: TimeDelta,
    hourly_keep: usize,
    daily_keep: usize,
}

impl Job {
    /// Runs until the process is stopped.
    async fn run(&self, db: &sqlx::SqlitePool) {
        println!(
            "{}",
            json!({"at": Utc::now(), "started": {"sync_dir": self.dir.root, "backups": self.backups,
                "backup_every_minutes": self.backup_every.num_minutes(), "hourly_keep": self.hourly_keep,
                "daily_keep": self.daily_keep}})
        );
        let minute = std::time::Duration::from_secs(60);
        let day = std::time::Duration::from_secs(24 * 3600);
        let mut last_series: Option<std::time::Instant> = None;
        let mut last_snapshot: Option<std::time::Instant> = None;
        let mut last_prune: Option<std::time::Instant> = None;
        loop {
            let now = Utc::now();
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
            if last_prune.is_none_or(|at| at.elapsed() >= day) {
                last_prune = Some(std::time::Instant::now());
                match ops::prune(db, now).await {
                    Ok(0) => {}
                    Ok(deleted) => println!("{}", json!({"at": now, "operations_deleted": deleted})),
                    Err(e) => eprintln!("{now} deleting old operation records failed: {e:#}"),
                }
            }
            std::io::Write::flush(&mut std::io::stdout()).ok();
            tokio::time::sleep(self.interval).await;
        }
    }
}
