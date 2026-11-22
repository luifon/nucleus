//! Session search (ADR-023): FTS5 retrieval over session transcripts —
//! the missing layer between T1 (raw transcripts) and T2 (promoted facts).
//!
//! Core owns `memory/session_index.db` (ADR-020 DB-ownership). The index is
//! derived from the transcripts while they exist, but it is NOT rebuildable:
//! Claude Code deletes transcripts after its cleanup period, and the index
//! keeps the turns of every eligible session whose transcript is gone. Those
//! rows are the only copy of that text (the skill-gap learner's backfill
//! reads them, ADR-038). So no code path removes the turns of a session
//! because its transcript file is missing, and the index is never rebuilt
//! from scratch: a full rescan would drop them. Back it up like source data.
//! Three operations:
//!
//! - [`update_index`] — incremental: (re)index transcripts whose
//!   mtime/size changed. Cheap enough to run before every query. It only
//!   visits files that exist; a row whose file is gone is left as it is.
//! - [`search`] — FTS5 match over turn text, newest-session-first bias
//!   via rank, optional agent + age filters.
//! - [`prune_junk`] — delete transcripts that never became eligible
//!   (no substantive exchange) once they are old enough. Dry-run by
//!   default; the `[session_search] prune_apply` toml flag arms it. It
//!   never touches an eligible session, whether or not its file exists.
//!
//! Eligibility (the junk gate): a transcript enters the index only with
//! ≥1 real user turn AND ≥1 assistant text turn after the standard
//! turn filtering (tool noise, system injections, date preambles — the
//! same `last_n_turns` filter the priming machinery uses), and only when
//! its agent label isn't a known synthetic (chat-title spawns etc.).

use crate::claude_session::{TranscriptEventKind, Turn, TurnRole, transcript_events};
use anyhow::{Context, Result};
use sqlx::{Row, SqlitePool};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const DB_PATH: &str = "memory/session_index.db";

/// Agent labels whose sessions are synthetic by construction — never
/// indexed, pruned when old. Matched as prefixes against the runs.jsonl
/// `agent` field (e.g. "chat-title", "healthcheck-probe").
pub const SYNTHETIC_AGENT_PREFIXES: &[&str] = &["chat-title", "healthcheck", "sstest", "test-skill"];

/// True when `agent` is one of the [`SYNTHETIC_AGENT_PREFIXES`].
pub fn is_synthetic_agent(agent: &str) -> bool {
    SYNTHETIC_AGENT_PREFIXES.iter().any(|p| agent.starts_with(p))
}

pub const MIGRATIONS: &[crate::migrate::Migration] = &[crate::migrate::Migration {
    version: 1,
    name: "adr023-session-index",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE IF NOT EXISTS indexed_sessions (
            session_id  TEXT PRIMARY KEY,
            path        TEXT NOT NULL,
            agent       TEXT,
            mtime       INTEGER NOT NULL,
            size        INTEGER NOT NULL,
            eligible    INTEGER NOT NULL,
            turn_count  INTEGER NOT NULL,
            indexed_at  TEXT NOT NULL
        );
        CREATE VIRTUAL TABLE IF NOT EXISTS turns_fts USING fts5(
            text,
            session_id UNINDEXED,
            agent UNINDEXED,
            role UNINDEXED,
            seq UNINDEXED,
            session_ts UNINDEXED,
            tokenize = 'porter unicode61'
        )",
    ),
}, crate::migrate::Migration {
    version: 2,
    name: "adr049-s11fix-start-cwd",
    // ADR-049 fix round of S11, M8: the folder the session started in (the
    // transcript's first `cwd`): a session whose transcript reached this
    // machine from another (a synced projects folder) started in that
    // machine's workspace, and only the machine it ran on reviews it.
    step: crate::migrate::Step::Sql("ALTER TABLE indexed_sessions ADD COLUMN start_cwd TEXT"),
}, crate::migrate::Migration {
    version: 3,
    name: "adr049-session-machine",
    step: crate::migrate::Step::Sql(
        "ALTER TABLE indexed_sessions ADD COLUMN machine TEXT;
         CREATE TABLE session_index_machine (
             singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
             id TEXT NOT NULL
         )",
    ),
}];

/// The node name in a swarm, or a local ID stored in this machine's index.
/// A reader of an older index can still read its legacy rows.
pub async fn machine(workspace_root: &Path, pool: Option<&SqlitePool>) -> Result<Option<String>> {
    let (swarm, node, _) = crate::config::load_swarm(workspace_root)?;
    if swarm.enabled {
        return Ok(Some(node));
    }
    let Some(pool) = pool else { return Ok(None) };
    let has_identity: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'session_index_machine')",
    )
    .fetch_one(pool)
    .await?;
    if !has_identity {
        return Ok(None);
    }
    Ok(sqlx::query_scalar("SELECT id FROM session_index_machine WHERE singleton = 1")
        .fetch_optional(pool)
        .await?)
}

/// The folder a transcript's session started in: the `cwd` of its first
/// line that has one (read from the first 64 KiB); `None` when none is
/// found.
pub fn start_cwd(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path).ok()?.take(64 * 1024).read_to_end(&mut buf).ok()?;
    String::from_utf8_lossy(&buf).lines().find_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()?.get("cwd")?.as_str().map(String::from))
}

/// Ownership metadata is valid only for the session the file names.
pub fn transcript_machine(path: &Path, session_id: &str) -> Option<String> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path).ok()?.take(64 * 1024).read_to_end(&mut buf).ok()?;
    String::from_utf8_lossy(&buf).lines().find_map(|line| {
        let row: serde_json::Value = serde_json::from_str(line).ok()?;
        if row.get("type")?.as_str()? != "nucleus-session-start" || row.get("sessionId")?.as_str()? != session_id {
            return None;
        }
        row.get("machine")?.as_str().filter(|machine| !machine.is_empty()).map(String::from)
    })
}

/// Ownership is a condition of reviewing a shared transcript folder.
/// In standalone and private-folder configurations the local filesystem
/// establishes which machine found the transcript.
pub struct TranscriptOwnership {
    shared: bool,
    projects: PathBuf,
    machine: String,
    starts: std::collections::HashSet<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub enum OwnershipDecision {
    Assigned(String),
    Dismissed,
}

impl TranscriptOwnership {
    pub fn load(workspace: &Path) -> Result<Self> {
        let (swarm, machine, _) = crate::config::load_swarm(workspace)?;
        let projects = crate::instance::claude_projects_dir(workspace);
        let detected = swarm.enabled && foreign_machine_marker(&projects, &machine);
        if detected && !swarm.transcripts_shared {
            tracing::warn!("shared projects directory detected; treating transcripts as shared");
        }
        let shared = swarm.enabled && (swarm.transcripts_shared || detected);
        Ok(Self {
            shared,
            projects,
            starts: if shared { load_session_starts_for_machine(workspace, &machine) } else { Default::default() },
            machine,
        })
    }

    pub(crate) fn is_shared(&self) -> bool {
        self.shared
    }

    pub fn local(&self, path: &Path, session: &str, indexed_owner: Option<&str>) -> Option<bool> {
        if !self.shared {
            return Some(true);
        }
        let read = self.marker(session).and_then(|marker| {
            match std::fs::read(marker) {
                Ok(bytes) => Ok(Some(serde_json::from_slice::<OwnershipDecision>(&bytes)?)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            }
        });
        match read {
            Ok(Some(OwnershipDecision::Assigned(owner))) => Some(owner == self.machine),
            Ok(Some(OwnershipDecision::Dismissed)) => Some(false),
            Ok(None) => transcript_machine(path, session)
                .or_else(|| indexed_owner.map(String::from))
                .map(|owner| owner == self.machine)
                .or_else(|| self.starts.contains(session).then_some(true)),
            Err(error) => {
                tracing::warn!(%session, %error, "could not read transcript ownership");
                None
            }
        }
    }

    fn marker(&self, session: &str) -> Result<PathBuf> {
        anyhow::ensure!(
            !session.is_empty() && session.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "invalid session ID"
        );
        Ok(self.projects.join(".nucleus-transcript-owners").join(session))
    }
}

pub(crate) async fn indexed_owners(pool: &SqlitePool) -> Result<HashMap<String, (PathBuf, Option<String>)>> {
    let has_machine: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pragma_table_info('indexed_sessions') WHERE name = 'machine')")
        .fetch_one(pool).await?;
    let column = if has_machine { "machine" } else { "NULL" };
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(&format!(
        "SELECT session_id, path, {column} FROM indexed_sessions"
    )).fetch_all(pool).await?;
    Ok(rows.into_iter().map(|(id, path, owner)| (id, (path.into(), owner))).collect())
}

pub async fn unowned_sessions(workspace: &Path) -> Result<Vec<String>> {
    let ownership = TranscriptOwnership::load(workspace)?;
    if !ownership.shared {
        return Ok(Vec::new());
    }
    let mut sessions = match open_read_only(workspace).await? {
        Some(pool) => indexed_owners(&pool).await?,
        None => HashMap::new(),
    };
    match std::fs::read_dir(&ownership.projects) {
        Ok(dirs) => {
            for dir in dirs {
                let dir = dir?;
                if !dir.file_type()?.is_dir() {
                    continue;
                }
                for entry in std::fs::read_dir(dir.path())? {
                    let entry = entry?;
                    let path = entry.path();
                    if !entry.file_type()?.is_file() || path.extension().is_none_or(|ext| ext != "jsonl") {
                        continue;
                    }
                    if let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) {
                        let indexed = sessions.entry(id.to_owned()).or_insert_with(|| (path.clone(), None));
                        if !indexed.0.exists() {
                            indexed.0 = path;
                        }
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let mut unknown: Vec<_> = sessions.into_iter().filter_map(|(id, (path, owner))| {
        ownership.local(&path, &id, owner.as_deref()).is_none().then_some(id)
    }).collect();
    unknown.sort_unstable();
    Ok(unknown)
}

pub async fn resolve_ownership(workspace: &Path, session: &str, decision: OwnershipDecision) -> Result<()> {
    use std::io::Write;
    let ownership = TranscriptOwnership::load(workspace)?;
    anyhow::ensure!(ownership.shared, "transcript ownership is assigned only with shared swarm transcripts");
    let marker = ownership.marker(session)?;
    if let OwnershipDecision::Assigned(machine) = &decision {
        anyhow::ensure!(
            !machine.is_empty() && machine.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "invalid machine name"
        );
    }
    anyhow::ensure!(unowned_sessions(workspace).await?.iter().any(|id| id == session), "this session does not await ownership");
    let parent = marker.parent().context("ownership folder missing")?;
    std::fs::create_dir_all(parent)?;
    let mut staging = tempfile::NamedTempFile::new_in(parent)?;
    staging.write_all(&serde_json::to_vec(&decision)?)?;
    staging.as_file().sync_all()?;
    staging.persist_noclobber(marker)?;
    Ok(())
}

/// Count transcripts for which ownership is still unresolved.
pub async fn unowned_transcripts(workspace_root: &Path) -> Result<i64> {
    Ok(i64::try_from(unowned_sessions(workspace_root).await?.len())?)
}

/// This database and its migrations (ADR-043).
pub const SCHEMA: crate::migrate::Schema = crate::migrate::Schema { db: DB_PATH, migrations: MIGRATIONS };

pub async fn open(workspace_root: &Path) -> Result<SqlitePool> {
    let pool = crate::db::open(&workspace_root.join(DB_PATH)).await?;
    crate::migrate::migrate(&pool, &SCHEMA).await?;
    Ok(pool)
}

/// The index opened read-only, for readers that must not create or change
/// it (the skill-gap learner). `None` when there is no index yet.
pub async fn open_read_only(workspace_root: &Path) -> Result<Option<SqlitePool>> {
    let path = workspace_root.join(DB_PATH);
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(crate::db::open_read_only(&path).await?))
}

/// An eligible session of the index.
#[derive(Debug, Clone)]
pub struct IndexedSession {
    pub session_id: String,
    /// The transcript path recorded when the session was indexed. The file
    /// may no longer exist.
    pub path: String,
    pub agent: Option<String>,
    /// Transcript mtime (unix seconds) when it was last indexed.
    pub mtime: i64,
    pub turn_count: i64,
    /// The folder the session started in (fix round of S11, M8).
    pub start_cwd: Option<String>,
    pub machine: Option<String>,
}

/// Every eligible session in the index, oldest first.
pub async fn eligible_sessions(pool: &SqlitePool) -> Result<Vec<IndexedSession>> {
    let has_start_cwd: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pragma_table_info('indexed_sessions') WHERE name = 'start_cwd')")
        .fetch_one(pool)
        .await?;
    let start_cwd = if has_start_cwd { "start_cwd" } else { "NULL" };
    let has_machine: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pragma_table_info('indexed_sessions') WHERE name = 'machine')")
        .fetch_one(pool)
        .await?;
    let machine = if has_machine { "machine" } else { "NULL" };
    let rows: Vec<(String, String, Option<String>, i64, i64, Option<String>, Option<String>)> = sqlx::query_as(&format!(
        "SELECT session_id, path, agent, mtime, turn_count, {start_cwd}, {machine} FROM indexed_sessions
          WHERE eligible = 1 ORDER BY mtime, session_id"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(session_id, path, agent, mtime, turn_count, start_cwd, machine)| IndexedSession {
            session_id,
            path,
            agent: agent.filter(|a| !a.is_empty()),
            mtime,
            turn_count,
            start_cwd,
            machine,
        })
        .collect())
}

/// One indexed turn: its position in the session (`seq`, from 0) and text.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexedTurn {
    pub seq: i64,
    pub role: TurnRole,
    pub text: String,
}

/// The indexed turns of `session_id` with `seq >= from_seq`, in order.
pub async fn session_turns(pool: &SqlitePool, session_id: &str, from_seq: i64) -> Result<Vec<IndexedTurn>> {
    let rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT text, role, CAST(seq AS INTEGER) FROM turns_fts
          WHERE session_id = ?1 AND CAST(seq AS INTEGER) >= ?2
          ORDER BY CAST(seq AS INTEGER)",
    )
    .bind(session_id)
    .bind(from_seq)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(text, role, seq)| IndexedTurn {
            seq,
            role: if role == "assistant" { TurnRole::Assistant } else { TurnRole::User },
            text,
        })
        .collect())
}

/// The Claude Code transcript dir for this workspace
/// (`$HOME/.claude/projects/<encoded-cwd>/`).
pub fn transcripts_dir(workspace_root: &Path) -> PathBuf {
    let encoded = crate::claude_session::project_dir_name(workspace_root);
    // A test instance's own configuration folder (ADR-049 package 2).
    crate::instance::claude_projects_dir(workspace_root).join(encoded)
}

/// The agent labels in the local runner log.
pub fn load_agent_map(workspace_root: &Path) -> HashMap<String, String> {
    let mut agents = HashMap::new();
    visit_run_logs(workspace_root, |row| {
        if let (Some(id), Some(agent)) = (row["session_id"].as_str(), row["agent"].as_str()) {
            agents.insert(id.to_owned(), agent.to_owned());
        }
    });
    agents
}

pub(crate) const SESSION_STARTS: &str = "memory/session-starts";
pub(crate) const PROJECT_MACHINES: &str = ".nucleus-transcript-machines";

fn foreign_machine_marker(projects: &Path, machine: &str) -> bool {
    std::fs::read_dir(projects.join(PROJECT_MACHINES)).is_ok_and(|entries| {
        entries.flatten().any(|entry| entry.file_name() != machine && entry.file_type().is_ok_and(|kind| kind.is_file()))
    })
}

fn mark_projects(projects: &Path, machine: &str) -> Result<()> {
    anyhow::ensure!(!machine.is_empty() && machine.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')), "invalid machine ID");
    let markers = projects.join(PROJECT_MACHINES);
    std::fs::create_dir_all(&markers)?;
    let selected = markers.join(machine);
    match std::fs::OpenOptions::new().write(true).create_new(true).open(selected) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.into()),
    }
}


pub(crate) fn record_session_start(workspace: &Path, input: &crate::agents::session_hook::HookInput) -> Result<()> {
    let Some(id) = input.session_id.as_deref().filter(|_| input.source.as_deref() == Some("startup")) else { return Ok(()) };
    anyhow::ensure!(uuid::Uuid::parse_str(id).is_ok(), "invalid startup session ID");
    let (swarm, machine, _) = crate::config::load_swarm(workspace)?;
    if !swarm.enabled {
        return Ok(());
    }
    let projects = crate::instance::claude_projects_dir(workspace);
    if let Err(error) = mark_projects(&projects, &machine) {
        tracing::warn!(%error, "could not record this machine in the projects folder");
    }
    let dir = workspace.join(SESSION_STARTS);
    std::fs::create_dir_all(&dir)?;
    let mut file = tempfile::NamedTempFile::new_in(&dir)?;
    serde_json::to_writer(file.as_file_mut(), &serde_json::json!({"session_id": id, "machine": machine}))?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(dir.join(id)) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.error.into()),
    }
}

fn load_session_starts_for_machine(workspace: &Path, machine: &str) -> std::collections::HashSet<String> {
    let mut starts = load_session_starts(workspace);
    if let Ok(entries) = std::fs::read_dir(workspace.join(SESSION_STARTS)) {
        for entry in entries.flatten() {
            let Ok(file) = std::fs::File::open(entry.path()) else { continue };
            let Ok(record) = serde_json::from_reader::<_, serde_json::Value>(file) else { continue };
            if let Some(id) = record["session_id"].as_str().filter(|id| {
                record["machine"].as_str() == Some(machine) && entry.file_name() == *id
            }) {
                starts.insert(id.to_string());
            }
        }
    }
    starts
}

/// Fresh session starts recorded by the local runners. A resume is not
/// evidence that this machine started the session.
pub fn load_session_starts(workspace_root: &Path) -> std::collections::HashSet<String> {
    let mut starts = std::collections::HashSet::new();
    visit_run_logs(workspace_root, |row| {
        if let Some(id) = row["session_id"].as_str().filter(|_| row["started_session"].as_bool() == Some(true)) {
            starts.insert(id.to_owned());
        }
    });
    starts
}

fn visit_run_logs(workspace_root: &Path, mut visit: impl FnMut(serde_json::Value)) {
    let Ok(agents) = std::fs::read_dir(workspace_root.join("memory/logs")) else { return };
    for agent in agents.flatten() {
        let Ok(content) = std::fs::read_to_string(agent.path().join("runs.jsonl")) else { continue };
        for row in content.lines().filter_map(|line| serde_json::from_str(line).ok()) {
            visit(row);
        }
    }
}

/// The ADR-023 junk gate. Emptiness is a CONTENT property — even a no-op
/// spawn writes ~20 KB of boilerplate, so file size proves nothing.
pub fn is_substantive(turns: &[Turn], agent: Option<&str>) -> bool {
    if agent.is_some_and(is_synthetic_agent) {
        return false;
    }
    let users = turns.iter().filter(|t| t.role == TurnRole::User).count();
    let assistants = turns.iter().filter(|t| t.role == TurnRole::Assistant).count();
    users >= 1 && assistants >= 1
}

#[derive(Debug, Default)]
pub struct UpdateStats {
    pub scanned: usize,
    pub indexed: usize,
    pub skipped_unchanged: usize,
    pub ineligible: usize,
}

/// Incrementally (re)index every transcript in this workspace's project
/// dir. A session whose (mtime, size) matches its indexed row is skipped;
/// changed sessions are re-extracted and their FTS rows replaced.
pub async fn update_index(pool: &SqlitePool, workspace_root: &Path) -> Result<UpdateStats> {
    let mut stats = UpdateStats::default();
    let dir = transcripts_dir(workspace_root);
    let agent_map = load_agent_map(workspace_root);
    let ownership = TranscriptOwnership::load(workspace_root)?;
    let owner = match machine(workspace_root, Some(pool)).await? {
        Some(id) => id,
        None => {
            sqlx::query(
                "INSERT INTO session_index_machine (singleton, id) VALUES (1, ?1)
                 ON CONFLICT(singleton) DO NOTHING",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .execute(pool)
            .await?;
            machine(workspace_root, Some(pool)).await?.context("session index machine ID missing")?
        }
    };

    // Rows from before migration 3 keep their text, including when the
    // transcript has since expired. A shared directory requires evidence
    // or an explicit assignment before its legacy rows acquire an owner.
    if ownership.shared {
        let legacy: Vec<(String, String)> = sqlx::query_as(
            "SELECT session_id, path FROM indexed_sessions WHERE machine IS NULL",
        ).fetch_all(pool).await?;
        for (id, path) in legacy {
            if ownership.local(Path::new(&path), &id, None) == Some(true) {
                sqlx::query("UPDATE indexed_sessions SET machine = ?1 WHERE session_id = ?2 AND machine IS NULL")
                    .bind(&owner).bind(id).execute(pool).await?;
            }
        }
    } else {
        sqlx::query("UPDATE indexed_sessions SET machine = ?1 WHERE machine IS NULL")
            .bind(&owner).execute(pool).await?;
    }

    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return Ok(stats), // no transcripts yet — empty index
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(session_id) = path.file_stem().and_then(|s| s.to_str()).map(String::from) else {
            continue;
        };
        let Ok(meta) = entry.metadata() else { continue };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let size = meta.len() as i64;
        stats.scanned += 1;

        let existing: Option<(i64, i64, Option<String>)> = sqlx::query_as(
            "SELECT mtime, size, machine FROM indexed_sessions WHERE session_id = ?1",
        )
        .bind(&session_id)
        .fetch_optional(pool)
        .await?;
        let indexed_owner = existing.as_ref().and_then(|(_, _, machine)| machine.as_deref());
        if ownership.local(&path, &session_id, indexed_owner) != Some(true) {
            continue;
        }
        if existing.as_ref().is_some_and(|(old_mtime, old_size, _)| (*old_mtime, *old_size) == (mtime, size)) {
            stats.skipped_unchanged += 1;
            continue;
        }

        // A transcript that cannot be read now (deleted after the directory
        // listing, unreadable) keeps its indexed turns: they may be the
        // only copy left.
        let turns: Vec<Turn> = match transcript_events(&path, 0) {
            Ok(read) => read
                .events
                .into_iter()
                .filter_map(|e| match e.kind {
                    TranscriptEventKind::Text { role, text, .. } => Some(Turn { role, text }),
                    _ => None,
                })
                .collect(),
            Err(e) => {
                tracing::warn!(session = %session_id, "session index: cannot read the transcript, keeping its rows: {e}");
                continue;
            }
        };
        let cwd = start_cwd(&path);
        let agent = agent_map.get(&session_id).cloned();
        let eligible = is_substantive(&turns, agent.as_deref());
        let session_ts = chrono::DateTime::from_timestamp(mtime, 0)
            .map(|d| d.to_rfc3339())
            .unwrap_or_default();

        let mut tx = pool.begin().await?;
        sqlx::query("DELETE FROM turns_fts WHERE session_id = ?1")
            .bind(&session_id)
            .execute(&mut *tx)
            .await?;
        if eligible {
            for (seq, turn) in turns.iter().enumerate() {
                sqlx::query(
                    "INSERT INTO turns_fts (text, session_id, agent, role, seq, session_ts)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .bind(&turn.text)
                .bind(&session_id)
                .bind(agent.as_deref().unwrap_or(""))
                .bind(match turn.role {
                    TurnRole::User => "user",
                    TurnRole::Assistant => "assistant",
                })
                .bind(seq as i64)
                .bind(&session_ts)
                .execute(&mut *tx)
                .await?;
            }
        }
        sqlx::query(
            "INSERT INTO indexed_sessions
                (session_id, path, agent, mtime, size, eligible, turn_count, indexed_at, start_cwd, machine)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(session_id) DO UPDATE SET
                path=excluded.path, agent=excluded.agent, mtime=excluded.mtime,
                size=excluded.size, eligible=excluded.eligible,
                turn_count=excluded.turn_count, indexed_at=excluded.indexed_at,
                start_cwd=COALESCE(excluded.start_cwd, indexed_sessions.start_cwd),
                machine=excluded.machine",
        )
        .bind(&session_id)
        .bind(path.to_string_lossy().as_ref())
        .bind(agent.as_deref())
        .bind(mtime)
        .bind(size)
        .bind(eligible as i64)
        .bind(turns.len() as i64)
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(cwd)
        .bind(&owner)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        if eligible {
            stats.indexed += 1;
        } else {
            stats.ineligible += 1;
        }
    }
    Ok(stats)
}

#[derive(Debug)]
pub struct Hit {
    pub session_id: String,
    pub agent: String,
    pub role: String,
    pub session_ts: String,
    pub snippet: String,
}

/// FTS5 search over indexed turns. `agent` filters by run-log label
/// (prefix match, so "whatsapp" covers whatsapp-dm etc.); `days` bounds
/// session age.
pub async fn search(
    pool: &SqlitePool,
    query: &str,
    agent: Option<&str>,
    days: Option<i64>,
    limit: i64,
) -> Result<Vec<Hit>> {
    let mut sql = String::from(
        "SELECT snippet(turns_fts, 0, '[', ']', ' … ', 16) AS snip,
                session_id, agent, role, session_ts
           FROM turns_fts
          WHERE turns_fts MATCH ?1",
    );
    if agent.is_some() {
        sql.push_str(" AND agent LIKE ?3 || '%'");
    }
    if days.is_some() {
        sql.push_str(" AND session_ts >= ?4");
    }
    sql.push_str(" ORDER BY rank LIMIT ?2");

    let cutoff = days
        .map(|d| (chrono::Utc::now() - chrono::Duration::days(d)).to_rfc3339())
        .unwrap_or_default();
    let rows = sqlx::query(&sql)
        .bind(query)
        .bind(limit)
        .bind(agent.unwrap_or(""))
        .bind(&cutoff)
        .fetch_all(pool)
        .await
        .context("fts query failed (check FTS5 syntax: bare words, OR, \"phrases\")")?;
    Ok(rows
        .into_iter()
        .map(|r| Hit {
            snippet: r.get("snip"),
            session_id: r.get("session_id"),
            agent: r.get("agent"),
            role: r.get("role"),
            session_ts: r.get("session_ts"),
        })
        .collect())
}

#[derive(Debug, Default)]
pub struct PruneStats {
    pub candidates: usize,
    pub deleted: usize,
    pub dry_run: bool,
}

/// Delete ineligible transcripts older than `max_age_days`, IN FULL
/// (transcript file + index row). Eligible sessions are never touched.
/// `apply=false` (the default posture) only reports what would go.
pub async fn prune_junk(
    pool: &SqlitePool,
    workspace_root: &Path,
    apply: bool,
    max_age_days: i64,
) -> Result<PruneStats> {
    let mut stats = PruneStats { dry_run: !apply, ..Default::default() };
    let cutoff = chrono::Utc::now().timestamp() - max_age_days * 86_400;
    let dir = transcripts_dir(workspace_root);

    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT session_id, path FROM indexed_sessions
          WHERE eligible = 0 AND mtime < ?1",
    )
    .bind(cutoff)
    .fetch_all(pool)
    .await?;

    for (session_id, path) in rows {
        let p = PathBuf::from(&path);
        // Safety: only ever delete .jsonl files inside THIS workspace's
        // transcript dir — a moved/aliased row must not reach elsewhere.
        if !p.starts_with(&dir) || p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        stats.candidates += 1;
        if !apply {
            continue;
        }
        if p.exists() {
            std::fs::remove_file(&p).with_context(|| format!("deleting {}", p.display()))?;
        }
        sqlx::query("DELETE FROM indexed_sessions WHERE session_id = ?1")
            .bind(&session_id)
            .execute(pool)
            .await?;
        stats.deleted += 1;
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(role: TurnRole, text: &str) -> Turn {
        Turn { role, text: text.to_string() }
    }

    #[test]
    fn substantive_needs_both_sides() {
        let both = [turn(TurnRole::User, "hi"), turn(TurnRole::Assistant, "hello")];
        let user_only = [turn(TurnRole::User, "hi")];
        let assistant_only = [turn(TurnRole::Assistant, "boot banner")];
        assert!(is_substantive(&both, None));
        assert!(!is_substantive(&user_only, None));
        assert!(!is_substantive(&assistant_only, None));
        assert!(!is_substantive(&[], None));
    }

    #[test]
    fn synthetic_agents_never_eligible() {
        let both = [turn(TurnRole::User, "hi"), turn(TurnRole::Assistant, "hello")];
        for a in ["chat-title", "healthcheck-probe", "sstest", "test-skill"] {
            assert!(!is_substantive(&both, Some(a)), "agent {a} must be excluded");
        }
        assert!(is_substantive(&both, Some("whatsapp-dm")));
        assert!(is_substantive(&both, Some("chat"))); // NOT chat-title
    }

    /// End-to-end against a temp workspace: index synthetic transcripts,
    /// search, prune. Exercises the real FTS5 schema + gate + safety rails.
    #[tokio::test]
    async fn index_search_prune_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("ws");
        std::fs::create_dir_all(workspace.join("memory")).unwrap();
        std::fs::write(workspace.join("nucleus.toml"), "[instance]
test = true
").unwrap();
        let dir = transcripts_dir(&workspace);
        std::fs::create_dir_all(&dir).unwrap();

        let substantive = r#"{"type":"user","message":{"role":"user","content":"what did we decide about the orçamento adm fee?"}}
{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"We left the orçamento admin fee at 10% pending confirmation."}]}}"#;
        std::fs::write(dir.join("aaaa-real.jsonl"), substantive).unwrap();
        let junk = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"boot banner only"}]}}"#;
        std::fs::write(dir.join("bbbb-junk.jsonl"), junk).unwrap();

        let logs = workspace.join("memory/logs/test");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("runs.jsonl"), concat!(
            "{\"session_id\":\"bbbb-junk\",\"agent\":\"terminal\",\"started_session\":true}\n",
        )).unwrap();

        let pool = open(&workspace).await.unwrap();
        let stats = update_index(&pool, &workspace).await.unwrap();
        assert_eq!(stats.scanned, 2);
        assert_eq!(stats.indexed, 1);
        assert_eq!(stats.ineligible, 1);

        // unchanged files are skipped on the next pass
        let again = update_index(&pool, &workspace).await.unwrap();
        assert_eq!(again.skipped_unchanged, 2);

        let hits = search(&pool, "orçamento", None, None, 10).await.unwrap();
        assert!(!hits.is_empty());
        assert!(hits[0].session_id.contains("aaaa-real"));

        // porter stemming: "deciding" matches "decide"
        let stemmed = search(&pool, "deciding", None, None, 10).await.unwrap();
        assert!(!stemmed.is_empty());

        // prune: dry-run touches nothing even for old junk
        sqlx::query("UPDATE indexed_sessions SET mtime = 0 WHERE eligible = 0")
            .execute(&pool)
            .await
            .unwrap();
        let dry = prune_junk(&pool, &workspace, false, 14).await.unwrap();
        assert_eq!((dry.candidates, dry.deleted), (1, 0));
        assert!(dir.join("bbbb-junk.jsonl").exists());

        // apply: junk deleted in full, eligible transcript untouched
        let real = prune_junk(&pool, &workspace, true, 14).await.unwrap();
        assert_eq!((real.candidates, real.deleted), (1, 1));
        assert!(!dir.join("bbbb-junk.jsonl").exists());
        assert!(dir.join("aaaa-real.jsonl").exists());

        // Claude Code's cleanup deletes the eligible transcript: its turns
        // stay in the index through update_index and prune_junk, even when
        // the row is old enough to be a prune candidate by age.
        std::fs::remove_file(dir.join("aaaa-real.jsonl")).unwrap();
        sqlx::query("UPDATE indexed_sessions SET mtime = 0").execute(&pool).await.unwrap();
        let after = update_index(&pool, &workspace).await.unwrap();
        assert_eq!(after.scanned, 0);
        let pruned = prune_junk(&pool, &workspace, true, 14).await.unwrap();
        assert_eq!((pruned.candidates, pruned.deleted), (0, 0));
        let kept = eligible_sessions(&pool).await.unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].session_id, "aaaa-real");
        let turns = session_turns(&pool, "aaaa-real", 0).await.unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!((turns[0].seq, turns[0].role), (0, TurnRole::User));
        assert!(turns[1].text.contains("10%"));
        assert_eq!(session_turns(&pool, "aaaa-real", 1).await.unwrap().len(), 1);
        assert!(!search(&pool, "orçamento", None, None, 10).await.unwrap().is_empty());
        std::fs::write(dir.join("unowned-one.jsonl"), substantive).unwrap();
        std::fs::write(dir.join("unowned-two.jsonl"), substantive).unwrap();
        let source = crate::needs_you::sources::UnownedTranscripts { workspace_root: workspace.clone() };
        let pending = crate::needs_you::Source::pending(&source).await.unwrap();
        assert!(pending.is_empty());
        assert_eq!(unowned_transcripts(&workspace).await.unwrap(), 0);
    }
    #[test]
    fn a_terminal_start_identifies_its_machine_and_shared_folders_are_detected() {
        use crate::swarm::test_support::{self, PRIMARY};
        let root = tempfile::tempdir().unwrap();
        let ws = root.path();
        test_support::set_named_gate(ws, PRIMARY, "node-a", "transcripts_shared = true", "");
        let id = "db818ea2-9fd0-4ecb-941b-0010cda2b7ab";
        let input = crate::agents::session_hook::HookInput {
            session_id: Some(id.into()), source: Some("startup".into()), ..Default::default()
        };
        record_session_start(ws, &input).unwrap();
        let path = ws.join("transcript.jsonl");
        assert_eq!(TranscriptOwnership::load(ws).unwrap().local(&path, id, None), Some(true));

        test_support::set_named_gate(ws, PRIMARY, "node-b", "", "");
        assert_eq!(TranscriptOwnership::load(ws).unwrap().local(&path, id, None), None);
        let resumed = crate::agents::session_hook::HookInput { source: Some("resume".into()), ..input };
        record_session_start(ws, &resumed).unwrap();
        assert_eq!(TranscriptOwnership::load(ws).unwrap().local(&path, id, None), None);
    }

    #[tokio::test]
    async fn a_legacy_row_without_evidence_needs_an_owner_in_a_shared_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path();
        std::fs::create_dir(workspace.join("memory")).unwrap();
        std::fs::write(workspace.join("nucleus.toml"), "[instance]\ntest = true\n[swarm]\nenabled = true\ntranscripts_shared = true\n").unwrap();
        let dir = transcripts_dir(workspace);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("legacy.jsonl");
        std::fs::write(&path, "").unwrap();
        let pool = open(workspace).await.unwrap();
        sqlx::query("INSERT INTO indexed_sessions (session_id, path, mtime, size, eligible, turn_count, indexed_at)
            VALUES ('legacy', ?1, 0, 0, 1, 0, '')")
            .bind(path.to_string_lossy().as_ref()).execute(&pool).await.unwrap();
        assert_eq!(unowned_sessions(workspace).await.unwrap(), ["legacy"]);
        std::fs::write(dir.join("dismissed.jsonl"), "").unwrap();
        resolve_ownership(workspace, "dismissed", OwnershipDecision::Dismissed).await.unwrap();
        let (_, node, _) = crate::config::load_swarm(workspace).unwrap();
        resolve_ownership(workspace, "legacy", OwnershipDecision::Assigned(node.clone())).await.unwrap();
        assert!(unowned_sessions(workspace).await.unwrap().is_empty());
        update_index(&pool, workspace).await.unwrap();
        let owner: String = sqlx::query_scalar("SELECT machine FROM indexed_sessions WHERE session_id='legacy'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(owner, node);
    }

}
