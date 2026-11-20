//! The record of skill use (ADR-049 §4.4, first version).
//!
//! One row per use of a skill of the workspace's two skill trees: the
//! committed tree (`<workspace>/.claude/skills`, tier `repo`) and the private
//! tree (`<workspace>/.nucleus/.claude/skills`, tier `personal`). Each row
//! names the profile that used it (the agent label), the task and the
//! session. The lists of skills per profile are made from this record later;
//! today the dashboard's skills page and the skill-gap learner's idle archive
//! read the last use from it. The `last_used` frontmatter stamp is no longer
//! written (ruling D8.1).
//!
//! Writer: `nucleus skills record-use`, run by the `Skill` hook
//! (`tools/stamp-skill-last-used.py`): in every session Nucleus starts
//! through the `--settings` value (`crate::session_settings`, ADR-049 C4,
//! with this workspace named, whatever the session's folder), and in the
//! operator's own sessions of this repository through its project
//! settings. Every value the recorder stores comes from a session,
//! not from code, so:
//!
//! - the skill name is stored only when a skill of that directory name exists
//!   in one of the two trees at record time; every other name adds one to the
//!   day's count in `skill_use_unknown`, and its text is not stored;
//! - the agent label, the task id and the session id are bounded in length
//!   and character set ([`clean_label`], [`clean_id`]); a label that fails is
//!   stored as [`UNKNOWN_LABEL`], an id that fails as NULL;
//! - the agent label and the task id come from the start environment of the
//!   outermost Nucleus ancestor (`crate::proc_tree`), which a tool command of
//!   the session cannot change, never from the recorder's own environment.
//!
//! Rows are evidence written by sessions, not a grant. A session can run the
//! recorder itself (the hook and a tool command of the same session are both
//! children of its `claude` process), so it can record a use it did not make,
//! under its own label. The unique index `skill_uses_once` (migration 13)
//! keeps at most one row per tree, skill, label, session (or task) and UTC
//! day, so a session adds at most one false use per skill and day; every
//! reader counts distinct sessions and days, never rows. The later step that
//! builds per-profile skill lists must not take one use, or `operator` or
//! `unknown` rows, as proof that a profile needs a skill.
//!
//! The label `operator` covers every Claude session Nucleus did not start:
//! the operator's own terminal sessions and also Orca coordinators and
//! workers and any other automated Claude session in the workspace or its
//! linked worktrees (ADR-033's classification; they carry no
//! `NUCLEUS_SESSION`).
//!
//! Failures of the recorder are visible: the hook script appends one line
//! (`<UTC time>\t<kind>`, kinds in [`FAILURE_KINDS`]) to [`FAILURE_LOG`],
//! a file bounded to [`FAILURE_LOG_MAX`] bytes with one rotated copy. The
//! learner's archive does not run while the record looks broken
//! ([`Activity::archive_blocked`], [`Activity::archivable_since`]).
//!
//! Migration 12 creates the tables, stores the time the record starts
//! (`store_meta` key [`SINCE_KEY`]) and imports, once, the `last_used`
//! stamps the SKILL.md files of the two trees carry at that time, as rows of
//! source `import` (label [`UNKNOWN_LABEL`], no task, no session).

use crate::proc_tree::Origin;
use crate::skills::{LibraryRoots, SkillTier, SKILL_FILE};
use anyhow::Result;
use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use serde::Serialize;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The label of a use whose session could not be identified, and of an
/// imported stamp.
pub const UNKNOWN_LABEL: &str = "unknown";
/// The label of a use in the operator's own terminal or Claude session.
pub const OPERATOR_LABEL: &str = "operator";
/// `store_meta` key: when the record started (canonical UTC timestamp).
pub const SINCE_KEY: &str = "skill_uses_since";
/// Longest agent label and id stored.
pub const MAX_LABEL: usize = 64;
pub const MAX_ID: usize = 64;
/// The hook script's failure log, relative to the workspace root (the same
/// literal is in `tools/stamp-skill-last-used.py`; a test compares them).
pub const FAILURE_LOG: &str = "memory/logs/skill-use-failures.log";
/// The log's folder below `memory/`, its file and its rotated copy.
pub const FAILURE_DIR: &str = "logs";
pub const FAILURE_FILE: &str = "skill-use-failures.log";
pub const FAILURE_ROTATED: &str = "skill-use-failures.log.1";
/// The size at which the script moves the log to `<log>.1` (one copy kept).
pub const FAILURE_LOG_MAX: u64 = 64 * 1024;
/// The failure kinds the script writes (closed list).
pub const FAILURE_KINDS: &[&str] =
    &["missing-binary", "spawn", "timeout", "deadline", "settings", "store", "write", "payload", "failed"];
/// Exit codes of `nucleus skills record-use` the script maps to kinds.
pub const EXIT_SETTINGS: i32 = 10;
pub const EXIT_STORE: i32 = 11;
pub const EXIT_WRITE: i32 = 12;
pub const EXIT_DEADLINE: i32 = 13;
pub const EXIT_PAYLOAD: i32 = 14;
/// The archive runs only when a hook row is this recent.
pub const HOOK_SILENCE_DAYS: i64 = 7;
/// More failures than this in a skill's idle period keep it from the archive.
pub const MAX_FAILURES_IN_IDLE: usize = 3;
/// Rows older than this are folded into one summary row per skill and label.
pub const RETENTION_DAYS: i64 = 400;

pub const SCHEMA_SQL: &str = "CREATE TABLE IF NOT EXISTS skill_uses (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            skill       TEXT NOT NULL,
            tree        TEXT NOT NULL CHECK (tree IN ('personal','repo')),
            agent_label TEXT NOT NULL,
            task_id     TEXT,
            session_id  TEXT,
            source      TEXT NOT NULL CHECK (source IN ('hook','import')),
            used_at     TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS skill_uses_skill ON skill_uses(tree, skill, used_at);
        CREATE INDEX IF NOT EXISTS skill_uses_agent ON skill_uses(agent_label, used_at);
        CREATE TABLE IF NOT EXISTS skill_use_unknown (
            local_day TEXT PRIMARY KEY,
            uses      INTEGER NOT NULL
        )";

/// One of the two trees a recorded skill comes from.
fn tree_str(tier: SkillTier) -> Option<&'static str> {
    match tier {
        SkillTier::Personal | SkillTier::Repo => Some(tier.as_str()),
        _ => None,
    }
}

fn tree_of(s: &str) -> Option<SkillTier> {
    match s {
        "personal" => Some(SkillTier::Personal),
        "repo" => Some(SkillTier::Repo),
        _ => None,
    }
}

/// An agent label as stored: 1–[`MAX_LABEL`] characters of `A-Z a-z 0-9 . _
/// : -`; anything else is [`UNKNOWN_LABEL`].
pub fn clean_label(raw: Option<&str>) -> String {
    match raw.map(str::trim) {
        Some(v)
            if !v.is_empty()
                && v.len() <= MAX_LABEL
                && v.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-')) =>
        {
            v.to_string()
        }
        _ => UNKNOWN_LABEL.to_string(),
    }
}

/// A task or session id as stored: 1–[`MAX_ID`] characters of `A-Z a-z 0-9
/// _ -`; anything else is `None`.
pub fn clean_id(raw: Option<&str>) -> Option<String> {
    let v = raw?.trim();
    (!v.is_empty() && v.len() <= MAX_ID && v.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))
        .then(|| v.to_string())
}

/// The tree whose skill of this directory name a session loads, among the
/// two recorded trees. `None` for a name that is not a valid directory name
/// or that neither tree holds (a plugin skill `plugin:name`, a machine-wide
/// skill, a typo).
///
/// The name must equal a directory entry of the tree root exactly, letter
/// case included (the Mac's file system would find `PROBE/SKILL.md` for a
/// folder `probe`; that use would be stored under a name no reader matches).
///
/// A name in both trees (which CLAUDE.md Rule 11 forbids) is stored for the
/// committed tree only: Claude Code loads that copy (precedence `repo` over
/// `personal`), so the private copy is not in use, and the archive, which
/// reads only the private tree, may move it.
pub fn resolve_skill(roots: &LibraryRoots, raw: &str) -> Option<(String, SkillTier)> {
    let name = raw.trim();
    crate::skills::validate_dir_name(name).ok()?;
    for tier in [SkillTier::Repo, SkillTier::Personal] {
        let Some(root) = roots.root(tier) else { continue };
        let Ok(entries) = std::fs::read_dir(root) else { continue };
        let exact = entries.flatten().any(|e| e.file_name().to_str() == Some(name));
        if exact && root.join(name).join(SKILL_FILE).is_file() {
            return Some((name.to_string(), tier));
        }
    }
    None
}

/// What the hook payload carries that the recorder reads.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HookFields {
    /// The payload is a `Skill` tool call.
    pub is_skill: bool,
    pub skill: Option<String>,
    pub session_id: Option<String>,
}

/// Read the PostToolUse payload. A payload that is not JSON is taken as a
/// `Skill` call without a name (the hook is wired to that tool only), so it
/// is counted as an unknown skill rather than lost.
pub fn parse_hook(payload: &str) -> HookFields {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) else {
        return HookFields { is_skill: true, ..Default::default() };
    };
    let s = |p: &str| v.pointer(p).and_then(|x| x.as_str()).map(str::to_string);
    HookFields {
        is_skill: s("/tool_name").as_deref() == Some("Skill"),
        skill: s("/tool_input/skill").or_else(|| s("/tool_response/commandName")),
        session_id: s("/session_id"),
    }
}

/// Who used the skill, from the process tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Who {
    pub agent_label: String,
    pub task_id: Option<String>,
    pub session_id: Option<String>,
}

/// The label, task and session of a use. A Nucleus session gives its agent
/// label (or [`UNKNOWN_LABEL`] without one) and its task; the operator's
/// terminal or own session is [`OPERATOR_LABEL`]; a detached or unreadable
/// tree is [`UNKNOWN_LABEL`]. The session id is the payload's, else the one
/// the tree read from the `claude` arguments.
pub fn who(origin: &Origin, payload_session: Option<&str>) -> Who {
    let session = clean_id(payload_session);
    match origin {
        Origin::Nucleus(n) => Who {
            agent_label: clean_label(n.agent.as_deref()),
            task_id: clean_id(n.worker.as_deref()),
            session_id: session.or_else(|| clean_id(n.session_id.as_deref())),
        },
        Origin::Terminal => Who { agent_label: OPERATOR_LABEL.into(), task_id: None, session_id: session },
        Origin::OperatorSession { session_id } => Who {
            agent_label: OPERATOR_LABEL.into(),
            task_id: None,
            session_id: session.or_else(|| clean_id(session_id.as_deref())),
        },
        Origin::Detached | Origin::Unknown(_) => Who { agent_label: UNKNOWN_LABEL.into(), task_id: None, session_id: session },
    }
}

/// What one record call stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded {
    /// One row in `skill_uses`, or the row of this skill, label, session (or
    /// task) and day that was already there.
    Use { skill: String, tree: SkillTier },
    /// One more in the day's `skill_use_unknown` count.
    UnknownSkill,
    /// The payload is not a `Skill` call: nothing stored.
    NotASkillCall,
}

/// Record one hook call: at most one row (a second use by the same session
/// on the same day is ignored by the unique index), or one count. Nothing
/// else is written.
pub async fn record(pool: &SqlitePool, roots: &LibraryRoots, fields: &HookFields, who: &Who) -> Result<Recorded> {
    if !fields.is_skill {
        return Ok(Recorded::NotASkillCall);
    }
    let Some((skill, tier)) = fields.skill.as_deref().and_then(|n| resolve_skill(roots, n)) else {
        count_unknown(pool, &crate::skill_learner::auto_edit::local_day()).await?;
        return Ok(Recorded::UnknownSkill);
    };
    sqlx::query(
        "INSERT OR IGNORE INTO skill_uses (skill, tree, agent_label, task_id, session_id, source, used_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'hook', ?6)",
    )
    .bind(&skill)
    .bind(tree_str(tier))
    .bind(&who.agent_label)
    .bind(&who.task_id)
    .bind(&who.session_id)
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?;
    Ok(Recorded::Use { skill, tree: tier })
}

async fn count_unknown(pool: &SqlitePool, day: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO skill_use_unknown (local_day, uses) VALUES (?1, 1)
         ON CONFLICT (local_day) DO UPDATE SET uses = uses + 1",
    )
    .bind(day)
    .execute(pool)
    .await?;
    Ok(())
}

// ─── readers ────────────────────────────────────────────────────────────────

/// Uses of one skill by one profile in a window. Counts are of distinct
/// sessions (a task without a session id counts as one), tasks and UTC days,
/// never of rows.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UseLine {
    pub skill: String,
    pub tree: String,
    pub agent_label: String,
    pub sessions: i64,
    pub days: i64,
    pub tasks: i64,
    pub last_used: String,
}

/// SQL: distinct sessions (or tasks) and distinct days of the grouped rows.
const DISTINCT_SESSIONS: &str = "COUNT(DISTINCT COALESCE(session_id, task_id))";
const DISTINCT_DAYS: &str = "COUNT(DISTINCT substr(used_at, 1, 10))";

/// `nucleus skills uses`: recorded uses (source `hook`) since `since`,
/// grouped by skill and profile, newest first; and the unknown-skill count
/// of the days since then.
pub async fn uses(pool: &SqlitePool, profile: Option<&str>, since: &str) -> Result<(Vec<UseLine>, i64)> {
    let rows: Vec<(String, String, String, i64, i64, i64, String)> = sqlx::query_as(&format!(
        "SELECT skill, tree, agent_label, {DISTINCT_SESSIONS}, {DISTINCT_DAYS}, COUNT(DISTINCT task_id), MAX(used_at)
         FROM skill_uses
         WHERE source = 'hook' AND used_at >= ?1 AND (?2 IS NULL OR agent_label = ?2)
         GROUP BY skill, tree, agent_label
         ORDER BY MAX(used_at) DESC, skill, agent_label"
    ))
    .bind(since)
    .bind(profile)
    .fetch_all(pool)
    .await?;
    let lines = rows
        .into_iter()
        .map(|(skill, tree, agent_label, sessions, days, tasks, last_used)| UseLine {
            skill,
            tree,
            agent_label,
            sessions,
            days,
            tasks,
            last_used,
        })
        .collect();
    let since_day = since.get(..10).unwrap_or(since);
    let unknown: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(uses), 0) FROM skill_use_unknown WHERE local_day >= ?1")
        .bind(since_day)
        .fetch_one(pool)
        .await?;
    Ok((lines, unknown))
}

/// The record of one skill, for the dashboard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillRecord {
    /// The latest use of any source (an imported stamp included).
    pub last_used: Option<String>,
    /// Per profile (recorded uses only), most days first.
    pub used_by: Vec<crate::skills::SkillUser>,
}

/// Every skill's record, keyed by (tree, directory name).
pub async fn records(pool: &SqlitePool) -> Result<HashMap<(SkillTier, String), SkillRecord>> {
    let mut out: HashMap<(SkillTier, String), SkillRecord> = HashMap::new();
    let last: Vec<(String, String, String)> =
        sqlx::query_as("SELECT tree, skill, MAX(used_at) FROM skill_uses GROUP BY tree, skill").fetch_all(pool).await?;
    for (tree, skill, at) in last {
        if let Some(t) = tree_of(&tree) {
            out.entry((t, skill)).or_default().last_used = Some(at);
        }
    }
    let by: Vec<(String, String, String, i64, i64, String)> = sqlx::query_as(&format!(
        "SELECT tree, skill, agent_label, {DISTINCT_SESSIONS}, {DISTINCT_DAYS}, MAX(used_at) FROM skill_uses
         WHERE source = 'hook' GROUP BY tree, skill, agent_label
         ORDER BY {DISTINCT_DAYS} DESC, {DISTINCT_SESSIONS} DESC, agent_label"
    ))
    .fetch_all(pool)
    .await?;
    for (tree, skill, label, sessions, days, last_used) in by {
        if let Some(t) = tree_of(&tree) {
            out.entry((t, skill)).or_default().used_by.push(crate::skills::SkillUser { label, sessions, days, last_used });
        }
    }
    Ok(out)
}

/// Fill each personal and repo skill of a library with its record. Skills
/// of other tiers keep no record (their uses are counted as unknown).
pub fn attach(library: &mut crate::skills::SkillLibrary, records: &HashMap<(SkillTier, String), SkillRecord>) {
    for skill in library.personal.iter_mut().chain(library.repo.iter_mut()) {
        if let Some(r) = records.get(&(skill.tier, skill.dir_name.clone())) {
            skill.last_used = r.last_used.clone();
            skill.used_by = r.used_by.clone();
        }
    }
}

/// What the learner's idle archive reads for one tree.
#[derive(Debug, Clone, Default)]
pub struct Activity {
    /// When the record started; `None` when the store has no record yet.
    pub since: Option<DateTime<Utc>>,
    /// The latest use of each skill of the tree, any source.
    pub last: HashMap<String, DateTime<Utc>>,
    /// The latest row written by the hook, in any tree.
    pub last_hook: Option<DateTime<Utc>>,
    /// The hook script's failure log.
    pub failures: FailureLog,
}

/// Why the archive does not run at all.
pub const BLOCKED_SILENT: &str = "the record of skill use has no use recorded by the hook in the last 7 days";
pub const BLOCKED_NO_RECORD: &str = "the record of skill use has not started";

impl Activity {
    /// The latest evidence of use of `skill` the record has: its latest
    /// row, and never earlier than the start of the record (a skill without
    /// a row has had no chance to be recorded before it). `None` when the
    /// record has not started, which the archive treats as "do not archive".
    pub fn evidence(&self, skill: &str) -> Option<DateTime<Utc>> {
        let since = self.since?;
        Some(self.last.get(skill).map_or(since, |l| (*l).max(since)))
    }

    /// `Some(reason)` when the archive must not run at all: no record, or no
    /// row written by the hook in the last [`HOOK_SILENCE_DAYS`] days (the
    /// recorder may be failing, or no session runs a recorder that works).
    pub fn archive_blocked(&self, now: DateTime<Utc>) -> Option<&'static str> {
        if self.since.is_none() {
            return Some(BLOCKED_NO_RECORD);
        }
        match self.last_hook {
            Some(t) if now - t <= chrono::Duration::days(HOOK_SILENCE_DAYS) => None,
            _ => Some(BLOCKED_SILENT),
        }
    }

    /// The evidence of use of `skill` when the record can be trusted for its
    /// idle period, else `None` (archive nothing in doubt): more than
    /// [`MAX_FAILURES_IN_IDLE`] recorder failures since the evidence, or a
    /// failure log that was rotated after the evidence, so failures of the
    /// idle period may be lost.
    pub fn archivable_since(&self, skill: &str) -> Option<DateTime<Utc>> {
        let evidence = self.evidence(skill)?;
        if self.failures.complete_since.is_some_and(|c| c > evidence) {
            return None;
        }
        let failed = self.failures.times.iter().filter(|t| **t >= evidence).count();
        (failed <= MAX_FAILURES_IN_IDLE).then_some(evidence)
    }
}

/// The failure lines of the hook script's log and its rotated copy.
#[derive(Debug, Clone, Default)]
pub struct FailureLog {
    pub times: Vec<DateTime<Utc>>,
    /// `None` when the log was never rotated (it holds every failure);
    /// otherwise the time of its oldest line: failures before it are lost.
    pub complete_since: Option<DateTime<Utc>>,
}

impl FailureLog {
    pub fn since(&self, t: DateTime<Utc>) -> usize {
        self.times.iter().filter(|x| **x >= t).count()
    }
}

/// Read the failure log of a workspace (at most twice its size limit). A
/// line that does not parse is counted at the time of the line before it,
/// never dropped. An unreadable rotated copy counts as a rotation at an
/// unknown time (now), so the archive holds every skill.
pub fn read_failures(workspace_root: &Path) -> FailureLog {
    // C4-2: the log folder and files are opened without following a link
    // (`crate::memdir`); a log that cannot be read that way counts as a
    // rotation at an unknown time, so the archive holds every skill.
    let parse = |bytes: Vec<u8>| -> Vec<DateTime<Utc>> {
        let text = String::from_utf8_lossy(&bytes);
        let mut out = Vec::new();
        let mut prev = DateTime::<Utc>::MIN_UTC;
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let t = line.split('\t').next().and_then(parse_time).unwrap_or(prev);
            prev = t;
            out.push(t);
        }
        out
    };
    let mut log = FailureLog::default();
    let dir = match crate::memdir::open_subdir(workspace_root, FAILURE_DIR, false) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return log,
        Err(_) => {
            log.complete_since = Some(Utc::now());
            return log;
        }
    };
    let name = |n: &str| std::ffi::OsString::from(n);
    match crate::memdir::read_regular(&dir, &name(FAILURE_ROTATED), FAILURE_LOG_MAX * 2) {
        Ok(Some(b)) => {
            let old = parse(b);
            log.complete_since = Some(old.iter().min().copied().unwrap_or_else(Utc::now));
            log.times.extend(old);
        }
        Ok(None) => {}
        Err(_) => log.complete_since = Some(Utc::now()),
    }
    match crate::memdir::read_regular(&dir, &name(FAILURE_FILE), FAILURE_LOG_MAX * 2) {
        Ok(Some(b)) => log.times.extend(parse(b)),
        Ok(None) => {}
        Err(_) => log.complete_since = Some(Utc::now()),
    }
    log
}

/// Append one failure line (`<UTC time>\t<kind>`) for the recorder
/// itself, with the same rules as the hook script: the folder and the file
/// are opened without following a link, a file of another type refuses the
/// write, the file moves to its `.1` copy at [`FAILURE_LOG_MAX`] bytes.
/// Never fails the caller.
pub fn log_failure(workspace_root: &Path, kind: &str) {
    let kind = if FAILURE_KINDS.contains(&kind) { kind } else { "failed" };
    if let Ok(dir) = crate::memdir::open_subdir(workspace_root, FAILURE_DIR, true) {
        let line = format!("{}\t{kind}\n", Utc::now().format("%Y-%m-%dT%H:%M:%SZ"));
        let _ = crate::memdir::append_line(&dir, FAILURE_FILE, FAILURE_ROTATED, &line, FAILURE_LOG_MAX);
    }
}

/// What `nucleus skills uses` and the dashboard show about the recorder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct RecordHealth {
    /// The latest row written by the hook (canonical UTC time), any tree.
    pub last_hook_use: Option<String>,
    /// Recorder failures in the hook script's log in the last 7 days.
    #[ts(type = "number")]
    pub failures_7d: i64,
}

pub async fn last_hook_use(pool: &SqlitePool) -> Result<Option<String>> {
    Ok(sqlx::query_scalar("SELECT MAX(used_at) FROM skill_uses WHERE source = 'hook'").fetch_one(pool).await?)
}

pub async fn health(pool: Option<&SqlitePool>, workspace_root: &Path, now: DateTime<Utc>) -> Result<RecordHealth> {
    let last_hook_use = match pool {
        Some(p) => last_hook_use(p).await?,
        None => None,
    };
    let failures = read_failures(workspace_root);
    Ok(RecordHealth { last_hook_use, failures_7d: failures.since(now - chrono::Duration::days(7)) as i64 })
}

/// Retention, run by the learner's nightly pass: rows older than
/// [`RETENTION_DAYS`] are removed, after the latest of them for each tree,
/// skill and label is kept as one `summary` row when that key has no newer
/// row. One transaction. Returns the number of rows removed. The summary
/// row's session id is the marker `summary` (C8-10): an old row without
/// session or task (every imported stamp) has a different unique key, so
/// its summary is never dropped by the unique index.
pub async fn prune(pool: &SqlitePool, now: DateTime<Utc>) -> Result<u64> {
    let cutoff = (now - chrono::Duration::days(RETENTION_DAYS)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut conn = pool.acquire().await?;
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
    let result = async {
        sqlx::query(
            "INSERT OR IGNORE INTO skill_uses (skill, tree, agent_label, task_id, session_id, source, used_at)
             SELECT skill, tree, agent_label, NULL, 'summary', 'summary', MAX(used_at) FROM skill_uses o
             WHERE used_at < ?1 AND source != 'summary'
               AND NOT EXISTS (SELECT 1 FROM skill_uses n WHERE n.tree = o.tree AND n.skill = o.skill
                               AND n.agent_label = o.agent_label AND n.used_at >= ?1)
             GROUP BY tree, skill, agent_label",
        )
        .bind(&cutoff)
        .execute(&mut *conn)
        .await?;
        // Of the summaries, keep only the newest per key.
        sqlx::query(
            "DELETE FROM skill_uses WHERE source = 'summary' AND used_at < (
                 SELECT MAX(s.used_at) FROM skill_uses s WHERE s.source = 'summary' AND s.tree = skill_uses.tree
                 AND s.skill = skill_uses.skill AND s.agent_label = skill_uses.agent_label)",
        )
        .execute(&mut *conn)
        .await?;
        let removed = sqlx::query("DELETE FROM skill_uses WHERE used_at < ?1 AND source != 'summary'")
            .bind(&cutoff)
            .execute(&mut *conn)
            .await?
            .rows_affected();
        Ok::<_, anyhow::Error>(removed)
    }
    .await;
    match result {
        Ok(n) => {
            sqlx::query("COMMIT").execute(&mut *conn).await?;
            Ok(n)
        }
        Err(e) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            Err(e)
        }
    }
}

pub async fn activity(pool: &SqlitePool, tree: SkillTier) -> Result<Activity> {
    let since: Option<String> =
        sqlx::query_scalar("SELECT value FROM store_meta WHERE key = ?1").bind(SINCE_KEY).fetch_optional(pool).await?;
    let since = since.and_then(|s| parse_time(&s));
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT skill, MAX(used_at) FROM skill_uses WHERE tree = ?1 GROUP BY skill")
        .bind(tree_str(tree).unwrap_or(""))
        .fetch_all(pool)
        .await?;
    let last = rows.into_iter().filter_map(|(s, at)| parse_time(&at).map(|t| (s, t))).collect();
    let last_hook = last_hook_use(pool).await?.and_then(|s| parse_time(&s));
    Ok(Activity { since, last, last_hook, failures: FailureLog::default() })
}

fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s.trim()).ok().map(|d| d.with_timezone(&Utc))
}

// ─── migration 12 ───────────────────────────────────────────────────────────

/// The workspace of a store at `<workspace>/memory/skill_learner.db`; `None`
/// for a store elsewhere (a private snapshot, a test file), which imports
/// nothing.
async fn workspace_of(pool: &SqlitePool) -> Option<PathBuf> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as("PRAGMA database_list").fetch_all(pool).await.ok()?;
    let file = rows.into_iter().find(|(_, name, _)| name == "main").map(|(_, _, f)| PathBuf::from(f))?;
    let memory = file.parent()?;
    (memory.file_name()? == "memory").then(|| memory.parent().map(Path::to_path_buf)).flatten()
}

/// One `last_used` stamp found in a SKILL.md of the two trees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    pub skill: String,
    pub tree: SkillTier,
    pub used_at: String,
}

/// The `last_used` stamps of the skills in the workspace's personal and repo
/// trees: a date (`YYYY-MM-DD`, taken as 00:00 UTC, as the old archive rule
/// read it) or an RFC 3339 time, not later than `now`. Other values are
/// skipped.
pub fn stamps(workspace_root: &Path, now: DateTime<Utc>) -> Vec<Stamp> {
    let mut out = Vec::new();
    for (tier, root) in [
        (SkillTier::Repo, crate::skills::repo_skills_root(workspace_root)),
        (SkillTier::Personal, crate::skills::personal_skills_root(workspace_root)),
    ] {
        let Ok(entries) = std::fs::read_dir(&root) else { continue };
        for e in entries.flatten() {
            let Some(name) = e.file_name().to_str().map(str::to_string) else { continue };
            if crate::skills::validate_dir_name(&name).is_err() {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(e.path().join(SKILL_FILE)) else { continue };
            let Some(at) = stamp_of(&text).filter(|t| *t <= now) else { continue };
            out.push(Stamp {
                skill: name,
                tree: tier,
                used_at: at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            });
        }
    }
    out
}

fn stamp_of(text: &str) -> Option<DateTime<Utc>> {
    let fm = crate::skills::split_frontmatter(text)?;
    let line = fm.lines().find_map(|l| l.strip_prefix("last_used:"))?;
    let v = line.trim().trim_matches(|c| c == '"' || c == '\'');
    if let Ok(d) = chrono::NaiveDate::parse_from_str(v, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|dt| dt.and_utc());
    }
    parse_time(v)
}

/// Migration 12: the record's tables, its start time and the one-time
/// import of the stamps, in one `BEGIN IMMEDIATE` transaction. A store that
/// already has the start time is left alone, so the step runs once even
/// when two processes migrate at the same time.
pub(crate) fn migrate_v12(pool: &SqlitePool) -> BoxFuture<'_, Result<()>> {
    Box::pin(async move {
        let now = Utc::now();
        let found = match workspace_of(pool).await {
            Some(ws) => tokio::task::spawn_blocking(move || stamps(&ws, now)).await?,
            None => Vec::new(),
        };
        let mut conn = pool.acquire().await?;
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
        let result = async {
            for stmt in SCHEMA_SQL.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                sqlx::query(stmt).execute(&mut *conn).await?;
            }
            let started: Option<String> = sqlx::query_scalar("SELECT value FROM store_meta WHERE key = ?1")
                .bind(SINCE_KEY)
                .fetch_optional(&mut *conn)
                .await?;
            if started.is_some() {
                return Ok(());
            }
            sqlx::query("INSERT INTO store_meta (key, value) VALUES (?1, ?2)")
                .bind(SINCE_KEY)
                .bind(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
                .execute(&mut *conn)
                .await?;
            for s in &found {
                sqlx::query(
                    "INSERT INTO skill_uses (skill, tree, agent_label, task_id, session_id, source, used_at)
                     VALUES (?1, ?2, ?3, NULL, NULL, 'import', ?4)",
                )
                .bind(&s.skill)
                .bind(tree_str(s.tree))
                .bind(UNKNOWN_LABEL)
                .bind(&s.used_at)
                .execute(&mut *conn)
                .await?;
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        match result {
            Ok(()) => {
                sqlx::query("COMMIT").execute(&mut *conn).await?;
                Ok(())
            }
            Err(e) => {
                let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                Err(e)
            }
        }
    })
}

// ─── migration 13 ───────────────────────────────────────────────────────────

/// The `skill_uses` table of migration 13: `source` may also be `summary`
/// (retention, [`prune`]).
const V13_TABLE: &str = "CREATE TABLE skill_uses_v13 (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            skill       TEXT NOT NULL,
            tree        TEXT NOT NULL CHECK (tree IN ('personal','repo')),
            agent_label TEXT NOT NULL,
            task_id     TEXT,
            session_id  TEXT,
            source      TEXT NOT NULL CHECK (source IN ('hook','import','summary')),
            used_at     TEXT NOT NULL
        )";

/// At most one row per tree, skill, label, session (else task) and UTC day.
pub const ONCE_INDEX: &str = "CREATE UNIQUE INDEX IF NOT EXISTS skill_uses_once ON skill_uses
            (tree, skill, agent_label, COALESCE(session_id, task_id, ''), substr(used_at, 1, 10))";

/// Migration 13 (C8 review C8-2, C8-6): rebuild `skill_uses` with the
/// `summary` source, keep the first row of each (tree, skill, label,
/// session or task, day) and add the unique index. One `BEGIN IMMEDIATE`
/// transaction; a table that already allows `summary` is left alone.
pub(crate) fn migrate_v13(pool: &SqlitePool) -> BoxFuture<'_, Result<()>> {
    Box::pin(async move {
        let mut conn = pool.acquire().await?;
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
        let result = async {
            let current: Option<String> =
                sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'skill_uses'")
                    .fetch_optional(&mut *conn)
                    .await?;
            if current.as_deref().is_some_and(|t| t.contains("'summary'")) {
                return Ok(());
            }
            sqlx::query(V13_TABLE).execute(&mut *conn).await?;
            sqlx::query(
                "CREATE UNIQUE INDEX skill_uses_v13_once ON skill_uses_v13
                 (tree, skill, agent_label, COALESCE(session_id, task_id, ''), substr(used_at, 1, 10))",
            )
            .execute(&mut *conn)
            .await?;
            sqlx::query(
                "INSERT OR IGNORE INTO skill_uses_v13 (id, skill, tree, agent_label, task_id, session_id, source, used_at)
                 SELECT id, skill, tree, agent_label, task_id, session_id, source, used_at FROM skill_uses ORDER BY id",
            )
            .execute(&mut *conn)
            .await?;
            sqlx::query("DROP TABLE skill_uses").execute(&mut *conn).await?;
            sqlx::query("DROP INDEX skill_uses_v13_once").execute(&mut *conn).await?;
            sqlx::query("ALTER TABLE skill_uses_v13 RENAME TO skill_uses").execute(&mut *conn).await?;
            for stmt in [
                "CREATE INDEX IF NOT EXISTS skill_uses_skill ON skill_uses(tree, skill, used_at)",
                "CREATE INDEX IF NOT EXISTS skill_uses_agent ON skill_uses(agent_label, used_at)",
                ONCE_INDEX,
            ] {
                sqlx::query(stmt).execute(&mut *conn).await?;
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        match result {
            Ok(()) => {
                sqlx::query("COMMIT").execute(&mut *conn).await?;
                Ok(())
            }
            Err(e) => {
                let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                Err(e)
            }
        }
    })
}

#[cfg(test)]
#[path = "uses_tests.rs"]
mod tests;

/// ADR-049 S10: apply a returning node's change record to the record of
/// skill use in one transaction (uses on both nodes are kept).
pub async fn apply_change(workspace_root: &std::path::Path, rec: &crate::swarm::changes::ChangeRecord, rule: crate::swarm::rules::Rule) -> std::result::Result<crate::swarm::changes::Applied, String> {
    // ADR-049 S11: the tables with a rule that sends, and decisions
    // (`Rule::Exact`) about the tables the agent decides.
    let by_rule = ["skill_uses", "suggestions", "knowledge_suggestions", "agent_review_items", "agent_corrections", "review_runs", "trusted_files"];
    let by_decision = ["suggestions", "knowledge_suggestions", "agent_review_items", "auto_edits", "auto_reviews"];
    let ok = if rule == crate::swarm::rules::Rule::Exact { by_decision.contains(&rec.table.as_str()) } else { by_rule.contains(&rec.table.as_str()) };
    if !ok {
        return Err(format!("skill_learner.db:{} takes no records", rec.table));
    }
    let pool = super::open(workspace_root).await.map_err(|e| format!("{e:#}"))?;
    let skill_uses = rec.table == "skill_uses";
    let r = crate::swarm::changes::apply_with(&pool, rec, rule, &move |row| {
        if skill_uses {
            crate::swarm::changes::check_state(row, "tree", &["personal", "repo"])
        } else {
            Ok(())
        }
    })
    .await;
    pool.close().await;
    r
}
