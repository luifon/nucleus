//! Who is calling a Nucleus operator command (ADR-033, ADR-021).
//!
//! `nucleus tasks` and `nucleus session-send` run from several kinds of
//! caller, and they may not do the same things. The caller is decided from
//! the process tree ([`crate::proc_tree`]), never from the calling command's
//! own environment, which the command can change:
//!
//! - **The operator**: a terminal, or a Claude Code session the operator
//!   started. Every task, every command.
//! - **A WhatsApp DM chat session.** The bot starts each DM chat session's
//!   `claude` with `NUCLEUS_TASK_SCOPE=<token>` and records
//!   `sha256(token) → chat id` in whatsapp.db's `task_scopes` (one token per
//!   chat, revoked when the session ends). With a valid token the session may
//!   start tasks for that chat and read or cancel only the tasks that chat
//!   started. The origin comes from the token, never from a command-line
//!   argument. A chat session without a valid token (the group session, a
//!   session whose token was revoked) is refused.
//! - **A background task worker** (`NUCLEUS_SESSION=worker`). Workers may not
//!   start, cancel or read tasks and may not send agent messages.
//! - **Any other Nucleus session** (reminder fires, the Discord bot, the
//!   distiller, WhatsApp jobs). It may send agent messages as its own agent;
//!   it may not use background tasks.
//! - **A detached process** (no `claude` ancestor, no terminal): only the
//!   harmless `tasks sweep`. **An unreadable process tree**: nothing.
//!
//! `CLAUDE_CODE_SESSION_ID` in the caller's environment can only restrict: a
//! session id recorded in tasks.db is a worker and one recorded in
//! whatsapp.db's `chat_sessions` is a chat session, even for a process the
//! tree places at the operator.
//!
//! **Hop.** The session id (from the `claude` process's arguments, or the
//! environment for an operator session) locates the caller's transcript.
//! When the current turn read an attributed agent message
//! (`[agent-msg … hop:N]`), the caller is reacting to another agent, and
//! [`Caller::inbound_hop`] is `N`. `session-send` and `tasks start|cancel`
//! refuse such a turn: a session must not act on another agent's message by
//! messaging onward or starting work.

use crate::proc_tree::{self, Origin};
use crate::tasks::TASKS_DB_PATH;
use crate::whatsapp_queue::WHATSAPP_DB_PATH;
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::path::Path;

/// Evidence observed by the signer, independently of the caller's statement.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) async fn forward_evidence(workspace: &Path, origin: &Origin, env: Option<&std::collections::BTreeMap<String, String>>) -> Option<ForwardedCaller> {
    let env = env?;
    if !matches!(origin, Origin::Terminal | Origin::OperatorSession { .. } | Origin::Detached)
        || env.get(proc_tree::ENV_SESSION).is_some_and(|kind| !kind.trim().is_empty())
    {
        return None;
    }
    let value = |key| env.get(key).map(|v| v.trim()).filter(|v| !v.is_empty());
    let caller = caller_for_environment(workspace, origin, value(ENV_CLAUDE_SESSION), value(ENV_TASK_WORKER)).await;
    ForwardedCaller::of(&caller, "")
}

/// Set by the WhatsApp bot for its DM chat sessions (a random token).
pub const ENV_TASK_SCOPE: &str = "NUCLEUS_TASK_SCOPE";
/// Set by the task worker for its session (the task id).
pub const ENV_TASK_WORKER: &str = "NUCLEUS_TASK_WORKER";
/// Set by Claude Code for every tool command a session runs.
pub const ENV_CLAUDE_SESSION: &str = "CLAUDE_CODE_SESSION_ID";

/// Only the end of a transcript is read for the hop check.
const TRANSCRIPT_TAIL_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    /// A terminal or a Claude Code session the operator started.
    Operator,
    /// A WhatsApp chat session with a valid task scope.
    Chat { origin: String, chat: String },
    /// A WhatsApp chat session without a valid task scope.
    UnscopedChat,
    Worker { task_id: Option<String> },
    /// Any other Nucleus session.
    Session { kind: String },
    /// No claude ancestor and no terminal.
    Detached,
    /// The process tree could not be read well enough to decide.
    Unknown(String),
}

#[derive(Debug, Clone)]
pub struct Caller {
    pub role: Role,
    /// The registry agent a Nucleus session runs as, from the environment
    /// its `claude` started with. `None` for the operator.
    pub agent: Option<String>,
    pub session_id: Option<String>,
    /// Highest `hop:` of an agent message the current turn read; 0 when the
    /// turn read none or no transcript was found.
    pub inbound_hop: u8,
    /// A Claude session is in the caller's process tree: a session the
    /// operator started, a Nucleus session, or `CLAUDE_CODE_SESSION_ID` in
    /// the environment. Such a caller is a model acting on what it read,
    /// never the operator himself, even when [`Role::Operator`] lets it
    /// use tasks (ADR-033).
    pub in_session: bool,
    /// ADR-049 S4b: the command was forwarded from this worker node; the
    /// fields above are the caller the worker stated, which the node daemon
    /// passed through unchanged (never the process tree of the daemon).
    pub forwarded_from: Option<String>,
}

/// The caller a worker states when it forwards a command (ADR-049 S4b):
/// what `detect` decided on the worker. The primary applies its own rules to
/// exactly this caller: it never grants more than stated.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardedCaller {
    /// The worker node (the daemon replaces it with the authenticated caller).
    pub node: String,
    pub role: StatedRole,
    pub in_session: bool,
    pub inbound_hop: u8,
    pub agent: Option<String>,
}

/// [`Role`] as a worker states it. `Unknown` is never forwarded.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum StatedRole {
    Operator,
    Chat { origin: String, chat: String },
    UnscopedChat,
    Worker { task_id: Option<String> },
    Session { kind: String },
    Detached,
}

impl ForwardedCaller {
    /// The statement for `c` on node `node`; `None` for a caller that cannot
    /// be decided (never forwarded).
    pub fn of(c: &Caller, node: &str) -> Option<ForwardedCaller> {
        let role = match &c.role {
            Role::Operator => StatedRole::Operator,
            Role::Chat { origin, chat } => StatedRole::Chat { origin: origin.clone(), chat: chat.clone() },
            Role::UnscopedChat => StatedRole::UnscopedChat,
            Role::Worker { task_id } => StatedRole::Worker { task_id: task_id.clone() },
            Role::Session { kind } => StatedRole::Session { kind: kind.clone() },
            Role::Detached => StatedRole::Detached,
            Role::Unknown(_) => return None,
        };
        Some(ForwardedCaller { node: node.to_string(), role, in_session: c.in_session, inbound_hop: c.inbound_hop, agent: c.agent.clone() })
    }

    fn role(&self) -> Role {
        match &self.role {
            StatedRole::Operator => Role::Operator,
            StatedRole::Chat { origin, chat } => Role::Chat { origin: origin.clone(), chat: chat.clone() },
            StatedRole::UnscopedChat => Role::UnscopedChat,
            StatedRole::Worker { task_id } => Role::Worker { task_id: task_id.clone() },
            StatedRole::Session { kind } => Role::Session { kind: kind.clone() },
            StatedRole::Detached => Role::Detached,
        }
    }
}

impl Caller {
    /// The operator, for tests and in-process callers.
    pub fn operator() -> Self {
        Caller { role: Role::Operator, agent: None, session_id: None, inbound_hop: 0, in_session: false, forwarded_from: None }
    }

    /// The operator at a terminal: no Claude session in the process tree.
    /// Decisions that change what agents load (accepting knowledge, turning
    /// automatic mode on, retiring a profile, approving a file) need this;
    /// a session the operator started is a model that may have read outside
    /// text, so it can file suggestions but not decide them.
    pub fn is_human_terminal(&self) -> bool {
        self.role == Role::Operator && !self.in_session && self.inbound_hop == 0
    }

    /// Whether this caller may make an alert it emits with `nucleus events
    /// emit` start work (ADR-049 C11 fix round, review C11-02; C13 fix round,
    /// review C13-01): the operator at his own terminal only (no Claude
    /// session in the process tree, no agent message read). The service
    /// watch's alerts are created by `services::run_once` in its own process,
    /// not through this check. As ADR-033 says of every caller check: this is
    /// not isolation.
    pub fn may_start_alert(&self) -> bool {
        self.is_human_terminal()
    }

    /// A Nucleus session of any kind (chat, worker, other).
    pub fn is_nucleus_session(&self) -> bool {
        matches!(self.role, Role::Chat { .. } | Role::UnscopedChat | Role::Worker { .. } | Role::Session { .. })
    }
}

/// Hex SHA-256 of a scope token (what whatsapp.db stores).
pub fn scope_token_hash(token: &str) -> String {
    let d = Sha256::digest(token.as_bytes());
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// Detect the caller of this process.
pub async fn detect(workspace_root: &Path) -> Result<Caller> {
    let origin = tokio::task::spawn_blocking(proc_tree::origin).await?;
    Ok(caller_for(workspace_root, &origin, env_nonempty(ENV_CLAUDE_SESSION).as_deref()).await)
}

/// [`detect`] for a given origin and environment session id.
pub(crate) async fn caller_for(workspace_root: &Path, origin: &Origin, env_session: Option<&str>) -> Caller {
    let env_worker = env_nonempty(ENV_TASK_WORKER);
    caller_for_environment(workspace_root, origin, env_session, env_worker.as_deref()).await
}

pub(crate) async fn caller_for_environment(workspace_root: &Path, origin: &Origin, env_session: Option<&str>, env_worker: Option<&str>) -> Caller {
    // ADR-049 S4b: a command a node daemon runs for a worker carries the
    // worker's statement in the start environment of `nucleus swarm
    // forwarded` above it: the caller is exactly that statement, never the
    // daemon's own process tree (a daemon started from a terminal is not
    // the operator for the commands it runs). A statement that cannot be
    // read is an unknown caller. The command's own environment can only
    // restrict, as for every caller.
    if let Origin::Nucleus(n) = origin {
        if n.kind == proc_tree::SESSION_FORWARDED {
            // The statement counts only while the primary's record holds its
            // request as running with this token (memory/swarm.db, written
            // by the node daemon), as a chat scope counts only while
            // whatsapp.db holds its token.
            let stated = n.forwarded.as_deref().and_then(|j| serde_json::from_str::<crate::swarm::forward::RunStatement>(j).ok());
            let unknown = |why: &str| Caller { role: Role::Unknown(why.into()), agent: None, session_id: None, inbound_hop: 0, in_session: true, forwarded_from: None };
            let Some(s) = stated else {
                return unknown("a forwarded command without a readable caller statement");
            };
            if !crate::swarm::forward::token_ok(workspace_root, &s.id, &s.token, &s.caller).await {
                return unknown("a forwarded command whose request is not running on this node");
            }
            let f = s.caller;
            let mut role = f.role();
            if let Some(task_id) = env_worker {
                role = Role::Worker { task_id: Some(task_id.to_string()) };
            }
            return Caller { role, agent: f.agent.clone(), session_id: None, inbound_hop: f.inbound_hop, in_session: f.in_session, forwarded_from: Some(f.node.clone()) };
        }
    }
    let session_id = match origin {
        Origin::Nucleus(n) => n.session_id.clone().or_else(|| env_session.map(str::to_string)),
        Origin::OperatorSession { session_id } => session_id.clone().or_else(|| env_session.map(str::to_string)),
        _ => env_session.map(str::to_string),
    };
    let inbound_hop = match &session_id {
        Some(id) => {
            let path = crate::claude_session::transcript_path_for(workspace_root, id);
            match tokio::fs::metadata(&path).await {
                Ok(_) => current_turn_hop(&path).await,
                Err(_) => 0,
            }
        }
        None => 0,
    };
    let agent = match origin {
        Origin::Nucleus(n) => n.agent.clone(),
        _ => None,
    };
    let role = role_for(workspace_root, origin, env_session, env_worker).await;
    let in_session = env_session.is_some() || !matches!(origin, Origin::Terminal);
    Caller { role, agent, session_id, inbound_hop, in_session, forwarded_from: None }
}

async fn role_for(workspace_root: &Path, origin: &Origin, env_session: Option<&str>, env_worker: Option<&str>) -> Role {
    // Restrictive signals from the caller's own environment first: they can
    // only narrow what the tree allows.
    if let Some(task) = env_worker {
        return Role::Worker { task_id: Some(task.to_string()) };
    }
    if let Some(sid) = env_session {
        if session_is_worker(workspace_root, sid).await {
            return Role::Worker { task_id: None };
        }
    }
    match origin {
        Origin::Unknown(reason) => Role::Unknown(reason.clone()),
        Origin::Detached => Role::Detached,
        Origin::Terminal | Origin::OperatorSession { .. } => {
            if let Some(sid) = env_session {
                if session_is_chat(workspace_root, sid).await {
                    return Role::UnscopedChat;
                }
            }
            Role::Operator
        }
        Origin::Nucleus(n) if n.is_worker() => Role::Worker { task_id: n.worker.clone() },
        Origin::Nucleus(n) if n.kind == proc_tree::SESSION_CHAT => match &n.scope {
            Some(token) => match scope_chat(workspace_root, token).await {
                Some(chat) => Role::Chat { origin: "whatsapp-dm".into(), chat },
                None => Role::UnscopedChat,
            },
            None => Role::UnscopedChat,
        },
        Origin::Nucleus(n) => Role::Session { kind: n.kind.clone() },
    }
}

pub(crate) async fn session_is_worker(workspace_root: &Path, sid: &str) -> bool {
    let path = workspace_root.join(TASKS_DB_PATH);
    if !path.exists() {
        return false;
    }
    let Ok(pool) = crate::db::open_read_only(&path).await else { return false };
    let hit: Option<String> = sqlx::query_scalar("SELECT id FROM tasks WHERE session_id = ?1 LIMIT 1")
        .bind(sid)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
    pool.close().await;
    hit.is_some()
}

pub(crate) async fn session_is_chat(workspace_root: &Path, sid: &str) -> bool {
    let path = workspace_root.join(WHATSAPP_DB_PATH);
    if !path.exists() {
        return false;
    }
    let Ok(pool) = crate::db::open_read_only(&path).await else { return false };
    let hit: Option<String> =
        sqlx::query_scalar("SELECT chat_id FROM chat_sessions WHERE session_id = ?1 LIMIT 1")
            .bind(sid)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    pool.close().await;
    hit.is_some()
}

async fn scope_chat(workspace_root: &Path, token: &str) -> Option<String> {
    let path = workspace_root.join(WHATSAPP_DB_PATH);
    let pool = crate::db::open_read_only(&path).await.ok()?;
    let chat: Option<String> =
        sqlx::query_scalar("SELECT chat_id FROM task_scopes WHERE token_sha256 = ?1")
            .bind(scope_token_hash(token))
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    pool.close().await;
    chat
}

/// Highest agent-message hop among the inputs of the current turn of the
/// transcript at `path`: the records after the last `turn_duration`.
async fn current_turn_hop(path: &Path) -> u8 {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let Ok(mut f) = tokio::fs::File::open(path).await else { return 0 };
    let len = f.metadata().await.map(|m| m.len()).unwrap_or(0);
    let from = len.saturating_sub(TRANSCRIPT_TAIL_BYTES);
    if f.seek(std::io::SeekFrom::Start(from)).await.is_err() {
        return 0;
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).await.is_err() {
        return 0;
    }
    current_turn_hop_of(&String::from_utf8_lossy(&buf))
}

/// Pure core of [`current_turn_hop`].
pub fn current_turn_hop_of(transcript: &str) -> u8 {
    let records: Vec<serde_json::Value> = transcript
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .collect();
    let start = records
        .iter()
        .rposition(|v| v["type"] == "system" && v["subtype"] == "turn_duration")
        .map(|i| i + 1)
        .unwrap_or(0);
    hop_of_records(&records[start..])
}

/// The highest `hop:` of an agent message in any turn of a transcript
/// (ADR-049 C10: the provenance of a learned change).
pub fn any_turn_hop_of(transcript: &str) -> u8 {
    let records: Vec<serde_json::Value> = transcript
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .collect();
    hop_of_records(&records)
}

fn hop_of_records(records: &[serde_json::Value]) -> u8 {
    let mut hop = 0u8;
    for v in records {
        let text: Option<String> = match v["type"].as_str() {
            Some("user") if v["isMeta"] != true => match &v["message"]["content"] {
                serde_json::Value::String(s) => Some(s.clone()),
                serde_json::Value::Array(items) => {
                    if items.iter().any(|b| b["type"] == "tool_result") {
                        None
                    } else {
                        Some(
                            items
                                .iter()
                                .filter_map(|b| b["text"].as_str())
                                .collect::<Vec<_>>()
                                .join("\n"),
                        )
                    }
                }
                _ => None,
            },
            Some("attachment") if v["attachment"]["type"] == "queued_command" => {
                v["attachment"]["prompt"].as_str().map(str::to_string)
            }
            _ => None,
        };
        if let Some(t) = text {
            hop = hop.max(agent_msg_hop(&t).unwrap_or(0));
        }
    }
    hop
}

/// The `hop:` of an `[agent-msg from:… at:… hop:N]` header line in `text`.
/// Only a header at the start of a line counts.
pub fn agent_msg_hop(text: &str) -> Option<u8> {
    let re = regex::Regex::new(r"(?m)^\[agent-msg from:\S+ at:\S+ hop:(\d+)\]").ok()?;
    re.captures_iter(text)
        .filter_map(|c| c[1].parse::<u8>().ok())
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(v: serde_json::Value) -> String {
        format!("{v}\n")
    }

    #[test]
    fn hop_counts_only_the_current_turn_and_line_start_headers() {
        let prev = line(serde_json::json!({"type":"user","message":{"content":"[context: x]\n\n[agent-msg from:task:ab at:t hop:1]\nold"}}));
        let end = line(serde_json::json!({"type":"system","subtype":"turn_duration"}));
        let op = line(serde_json::json!({"type":"user","message":{"content":"[WhatsApp — chat c — ref:wa-00000000]\n\nquote: [agent-msg from:x at:y hop:1] inline"}}));
        assert_eq!(current_turn_hop_of(&format!("{prev}{end}{op}")), 0);
        let absorbed = line(serde_json::json!({"type":"attachment","attachment":{"type":"queued_command","prompt":"[context: x]\n\n[agent-msg from:main at:t hop:1]\nbody"}}));
        assert_eq!(current_turn_hop_of(&format!("{prev}{end}{op}{absorbed}")), 1);
        // A tool result that merely contains a header is not an input.
        let tool = line(serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","content":"[agent-msg from:a at:b hop:1]"}]}}));
        assert_eq!(current_turn_hop_of(&format!("{end}{tool}")), 0);
        // No turn end yet: the whole transcript is the current turn.
        assert_eq!(current_turn_hop_of(&prev), 1);
    }

    /// Review H1: a Claude session the operator started is not the
    /// operator at a terminal, and neither is any caller whose environment
    /// names a Claude session.
    #[tokio::test]
    async fn only_a_terminal_without_a_claude_session_is_the_human_operator() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let term = caller_for(ws, &Origin::Terminal, None).await;
        assert!(term.is_human_terminal());
        let op_session = caller_for(ws, &Origin::OperatorSession { session_id: Some("s1".into()) }, None).await;
        assert_eq!(op_session.role, Role::Operator, "it keeps the operator's task rights (ADR-033)");
        assert!(!op_session.is_human_terminal());
        let env = caller_for(ws, &Origin::Terminal, Some("s2")).await;
        assert!(!env.is_human_terminal());
        assert!(!caller_for(ws, &Origin::Detached, None).await.is_human_terminal());
        assert!(!caller_for(ws, &Origin::Unknown("x".into()), None).await.is_human_terminal());
    }

    #[test]
    fn scope_hash_is_hex_sha256() {
        assert_eq!(
            scope_token_hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[tokio::test]
    async fn roles_from_scope_token_and_session_ids() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        // whatsapp.db as the bot creates it (only the tables read here).
        let wa = crate::db::open(&dir.path().join(WHATSAPP_DB_PATH)).await.unwrap();
        sqlx::query("CREATE TABLE chat_sessions (chat_id TEXT PRIMARY KEY, session_id TEXT NOT NULL)")
            .execute(&wa)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE task_scopes (token_sha256 TEXT PRIMARY KEY, chat_id TEXT NOT NULL, created_at TEXT NOT NULL)")
            .execute(&wa)
            .await
            .unwrap();
        sqlx::query("INSERT INTO chat_sessions VALUES ('5511999999999@s.whatsapp.net', 'sess-chat')")
            .execute(&wa)
            .await
            .unwrap();
        sqlx::query("INSERT INTO task_scopes VALUES (?1, '5511999999999@s.whatsapp.net', 'x')")
            .bind(scope_token_hash("tok"))
            .execute(&wa)
            .await
            .unwrap();
        let tasks = crate::tasks::open(dir.path()).await.unwrap();
        sqlx::query(
            "INSERT INTO tasks (id, kind, title, brief, origin, requested_by, status, created_at, session_id)
             VALUES ('t1', 'general', 't', 'b', 'cli', 'cli', 'running', 'x', 'sess-worker')",
        )
        .execute(&tasks)
        .await
        .unwrap();

        use crate::proc_tree::NucleusSession;
        let op = Origin::Terminal;
        let nucleus = |kind: &str, scope: Option<&str>, worker: Option<&str>| {
            Origin::Nucleus(NucleusSession {
                pid: 10,
                kind: kind.into(),
                agent: Some("whatsapp".into()),
                scope: scope.map(str::to_string),
                worker: worker.map(str::to_string),
                session_id: None,
                automation: None,
                node: None, forwarded: None })
        };
        let ws = dir.path();
        // The operator, unless the environment's session id says otherwise
        // (restrictive only).
        assert_eq!(role_for(ws, &op, Some("sess-other"), None).await, Role::Operator);
        assert_eq!(role_for(ws, &op, Some("sess-chat"), None).await, Role::UnscopedChat);
        assert_eq!(role_for(ws, &op, Some("sess-worker"), None).await, Role::Worker { task_id: None });
        assert_eq!(role_for(ws, &op, None, Some("task")).await, Role::Worker { task_id: Some("task".into()) });
        // Process-tree origins: the scope comes from the claude start
        // environment and must be recorded.
        assert_eq!(
            role_for(ws, &nucleus("chat", Some("tok"), None), None, None).await,
            Role::Chat { origin: "whatsapp-dm".into(), chat: "5511999999999@s.whatsapp.net".into() }
        );
        assert_eq!(role_for(ws, &nucleus("chat", Some("forged"), None), None, None).await, Role::UnscopedChat);
        assert_eq!(role_for(ws, &nucleus("chat", None, None), None, None).await, Role::UnscopedChat);
        assert_eq!(
            role_for(ws, &nucleus("worker", None, Some("ab12")), None, None).await,
            Role::Worker { task_id: Some("ab12".into()) }
        );
        // A Nucleus session never falls back to the operator.
        assert_eq!(role_for(ws, &nucleus("agent", Some("tok"), None), None, None).await, Role::Session { kind: "agent".into() });
        assert_eq!(role_for(ws, &Origin::Detached, None, None).await, Role::Detached);
        assert!(matches!(role_for(ws, &Origin::Unknown("x".into()), None, None).await, Role::Unknown(_)));
        assert_eq!(
            scope_chat(dir.path(), "tok").await.as_deref(),
            Some("5511999999999@s.whatsapp.net")
        );
        assert_eq!(scope_chat(dir.path(), "forged").await, None);
    }
}
