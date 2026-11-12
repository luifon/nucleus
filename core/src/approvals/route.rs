//! Where requests and answers go (ADR-040 §4).
//!
//! - A background request gets a WhatsApp notice in the operator's DM at
//!   once; a chat request gets one after `chat_whatsapp_after_minutes`
//!   without an answer in its chat ([`tick`]). Notices are code-owned texts
//!   (`[approvals.texts]`) queued through `outbound_queue` to the target
//!   `dm` (target policy, secret filter), with the source `work:ask`: the
//!   bot routes the operator's next DM message to the ADR-036 interpreter,
//!   which reads approval answers (`crate::work::pipeline`).
//! - A decision (or an expiry, or a revocation) is typed into the waiting
//!   session as a code-written message ([`deliver`]): into its tmux pane,
//!   after the ADR-021 idle gate, or through the bot's inbox for the
//!   operator's WhatsApp DM chat session, whose window the turn engine owns.
//!   The message only tells the session what happened; the hook decides
//!   what runs, so a forged copy of it grants nothing.
//! - Every open request is listed in the ADR-046 view
//!   (`needs_you::sources::ApprovalRequests`) and on the dashboard.

use super::store::{self, Request};
use crate::config::ApprovalsConfig;
use anyhow::{bail, Result};
use sqlx::SqlitePool;
use std::path::Path;
use std::time::Duration;

/// Every message Nucleus types into a session about a request starts with
/// this. The hooks never read such a message as an operator answer.
pub const TYPED_PREFIX: &str = "[nucleus approvals]";

/// The bot-queue source of approval notices: a question the operator
/// answers in the DM (ADR-036 routing).
pub const NOTICE_SOURCE: &str = "work:ask";

/// The dashboard link of request `n`; empty without `NUCLEUS_PUBLIC_URL`.
pub fn request_link(public_url: Option<&str>, n: i64) -> String {
    match public_url.map(|u| u.trim_end_matches('/')).filter(|u| !u.is_empty()) {
        Some(u) => format!("{u}/approvals?request={n}"),
        None => String::new(),
    }
}

fn fill(template: &str, vars: &[(&str, &str)]) -> String {
    crate::work::one_line(&crate::work::fill_once(template, vars))
}

/// Longest reminder command a WhatsApp notice shows; a longer one is read on
/// the dashboard (never cut).
pub const NOTICE_COMMAND_MAX_CHARS: usize = 1500;

/// The WhatsApp notice of request `r`. A reminder-command request (ADR-041
/// M7) also shows the exact command, fenced, after the one-line notice: the
/// operator approves that text. The interpreter never receives it (it reads
/// only `what`).
pub fn notice_text(cfg: &ApprovalsConfig, public_url: Option<&str>, r: &Request) -> String {
    let line = notice_line(cfg, public_url, r);
    if r.kind() != Some(super::ActionKind::ReminderCommand) {
        return line;
    }
    match super::ReminderCommand::of_json(&r.identity_json) {
        Some(c) => format!("{line}\n\n{}", reminder_command_block(&c, &request_link(public_url, r.id))),
        None => line,
    }
}

/// The code-built text that shows a reminder command: the reminder, the
/// kind and the exact command, fenced, with every control or format
/// character written as a `\u{…}` escape
/// ([`super::command_files::visible`], review round 2 N3), then the files
/// the command runs with their hashes. A command whose shown text is longer
/// than [`NOTICE_COMMAND_MAX_CHARS`] or holds a fence is named by length and
/// left to the dashboard (`link`).
pub fn reminder_command_block(c: &super::ReminderCommand, link: &str) -> String {
    use super::command_files::{describe, hidden_count, visible};
    let mut head = format!("Reminder #{}, {} command (runs with sh -c outside the sandbox):", c.reminder, c.kind);
    let hidden = hidden_count(&c.command);
    if hidden > 0 {
        head = format!(
            "Reminder #{}, {} command (runs with sh -c outside the sandbox). It holds {hidden} control or format \
             character(s), for example a direction override, shown as \\u{{…}} escapes:",
            c.reminder, c.kind
        );
    }
    let shown = visible(&c.command);
    let files = describe(&c.files);
    let tail = if files.is_empty() { String::new() } else { format!("\n{}", files.join("\n")) };
    let chars = c.command.chars().count();
    if shown.chars().count() > NOTICE_COMMAND_MAX_CHARS || shown.contains("```") {
        let where_ = if link.is_empty() { "on the dashboard approvals page".to_string() } else { link.to_string() };
        return format!("{head} {chars} characters; read it before answering: {where_}{tail}");
    }
    format!("{head}\n```\n{shown}\n```{tail}")
}

fn notice_line(cfg: &ApprovalsConfig, public_url: Option<&str>, r: &Request) -> String {
    let n = r.id.to_string();
    let link = request_link(public_url, r.id);
    match r.route() {
        super::Route::Background => {
            let m = cfg.background_expiry_minutes.to_string();
            let template =
                if super::identity::allow_needs_dashboard(&r.tool) { &cfg.texts.notice_dashboard_only } else { &cfg.texts.notice_background };
            fill(template, &[("n", &n), ("agent", &r.agent), ("what", &r.what), ("minutes", &m), ("link", &link)])
        }
        super::Route::Chat => {
            let m = cfg.chat_whatsapp_after_minutes.to_string();
            fill(&cfg.texts.notice_chat_waiting, &[("n", &n), ("agent", &r.agent), ("what", &r.what), ("minutes", &m), ("link", &link)])
        }
    }
}

/// Queue request `r`'s WhatsApp notice once (keyed by its number) and mark
/// it queued.
pub async fn notify_whatsapp(
    workspace_root: &Path,
    pool: &SqlitePool,
    cfg: &ApprovalsConfig,
    public_url: Option<&str>,
    r: &Request,
) -> Result<()> {
    let wa = crate::whatsapp_queue::open(workspace_root).await?;
    let body = notice_text(cfg, public_url, r);
    crate::whatsapp_queue::enqueue_text_once(
        &wa,
        crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM,
        &body,
        NOTICE_SOURCE,
        &format!("approval:notice:{}", r.id),
    )
    .await?;
    wa.close().await;
    store::mark_whatsapp(pool, r.id).await
}

/// A code-written notice to the operator's DM that is not about one request
/// (a dashboard or terminal code lockout, review M6). Queued once per key.
pub async fn notify_operator(workspace_root: &Path, body: &str, key: &str) -> Result<()> {
    let wa = crate::whatsapp_queue::open(workspace_root).await?;
    crate::whatsapp_queue::enqueue_text_once(&wa, crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM, body, "approvals", key).await?;
    wa.close().await;
    Ok(())
}

/// The lockout notice text (code-built only).
pub fn lockout_text(where_: &str, lockout: u32, hard: bool, until: u64) -> String {
    if hard {
        format!(
            "Nucleus approvals: too many wrong confirmation codes on the {where_}. Code checks are locked until you run              `nucleus approvals totp-unlock` in your terminal. If this was not you, something is guessing your code."
        )
    } else {
        let mins = until.saturating_sub(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)) / 60;
        format!(
            "Nucleus approvals: wrong confirmation codes on the {where_} (lockout {lockout}); code checks are locked for              about {mins} minutes. If this was not you, something is guessing your code."
        )
    }
}

/// The code-written message typed into the session of request `r`.
pub fn decision_message(cfg: &ApprovalsConfig, r: &Request) -> Option<String> {
    let n = r.id;
    let m = cfg.grant_minutes;
    if r.kind() == Some(super::ActionKind::ReminderCommand) {
        return reminder_decision_message(r);
    }
    Some(match r.state.as_str() {
        "granted" => format!(
            "{TYPED_PREFIX} The operator approved request #{n}. Run exactly the same action again now, unchanged: it is \
             allowed once within {m} minutes. Any change makes it a new request."
        ),
        "denied" => format!(
            "{TYPED_PREFIX} The operator denied request #{n}. Do not run that action. Stop, or choose another path, and \
             say what you did instead."
        ),
        "expired" => format!(
            "{TYPED_PREFIX} Request #{n} expired without an answer from the operator. Do not run that action; report \
             that this step needs the operator's approval."
        ),
        "revoked" => format!(
            "{TYPED_PREFIX} Request #{n} was cancelled because Nucleus's authorization state was reset. If the action \
             is still needed, run it once more to ask again."
        ),
        _ => return None,
    })
}

/// The decision message of a reminder-command request: Nucleus records the
/// command itself at the next reminders tick, so the session runs nothing.
fn reminder_decision_message(r: &Request) -> Option<String> {
    let n = r.id;
    let what = match super::ReminderCommand::of_json(&r.identity_json) {
        Some(c) => format!("the {} command of reminder #{}", c.kind, c.reminder),
        None => "the reminder command".to_string(),
    };
    let again = match super::ReminderCommand::of_json(&r.identity_json) {
        Some(c) => format!("`nucleus reminders authorize {}`", c.reminder),
        None => "`nucleus reminders authorize <id>`".to_string(),
    };
    Some(match r.state.as_str() {
        "granted" => format!(
            "{TYPED_PREFIX} The operator approved request #{n}: {what} is recorded at the next reminders tick (within a \
             minute) and runs from then on. Do not run anything for it."
        ),
        "denied" => format!(
            "{TYPED_PREFIX} The operator denied request #{n}: {what} will not run. Tell the operator; change or cancel \
             the reminder if he asks."
        ),
        "expired" => format!(
            "{TYPED_PREFIX} Request #{n} expired without an answer: {what} does not run. {again} asks again."
        ),
        "revoked" => format!(
            "{TYPED_PREFIX} Request #{n} was cancelled because Nucleus's authorization state was reset: {what} does not \
             run. {again} asks again."
        ),
        _ => return None,
    })
}

/// Type request `r`'s decision message into its session.
pub async fn deliver(workspace_root: &Path, pool: &SqlitePool, cfg: &ApprovalsConfig, r: &Request) -> Result<()> {
    let Some(text) = decision_message(cfg, r) else {
        return store::mark_notified(pool, r.id, Some("no message for this state")).await;
    };
    let result = match r.delivery() {
        super::Delivery::Pane(pane, socket) => type_into_pane(&pane, socket.as_deref(), &text).await,
        super::Delivery::WhatsappDm => {
            let wa = crate::whatsapp_queue::open(workspace_root).await?;
            let res = crate::whatsapp_queue::enqueue_inbox(
                &wa,
                crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM,
                "nucleus-approvals",
                &text,
                "approvals",
                Some(&format!("approval:decision:{}:{}", r.id, r.state)),
            )
            .await
            .map(|_| ());
            wa.close().await;
            res
        }
        // A node's worker session: its task's worker types the message
        // through the daemon (`super::remote::due_messages`).
        super::Delivery::Task(_) => Err(anyhow::anyhow!("the session runs on a node; its task's worker types the message")),
        super::Delivery::None => Err(anyhow::anyhow!("the session has no place Nucleus can type into")),
    };
    match result {
        Ok(()) => store::mark_notified(pool, r.id, None).await,
        Err(e) => store::mark_notified(pool, r.id, Some(&format!("{e:#}"))).await,
    }
}

/// The socket path of the default tmux server, if one runs.
async fn default_socket() -> Option<String> {
    let out = tokio::process::Command::new("tmux")
        .env_remove("TMUX")
        .args(["display-message", "-p", "#{socket_path}"])
        .output()
        .await
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

async fn type_into_pane(pane: &str, socket: Option<&str>, text: &str) -> Result<()> {
    // A pane id names a pane of one tmux server; on another server the same
    // id is an unrelated pane (review L2). Type only into the default
    // server's panes, which is where Nucleus's helpers type.
    if let Some(sock) = socket {
        match default_socket().await {
            Some(d) if d == sock => {}
            _ => bail!("the session runs on another tmux server ({sock}); Nucleus does not type into it"),
        }
    }
    let exists = tokio::process::Command::new("tmux")
        .args(["display-message", "-p", "-t", pane, "#{pane_id}"])
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !exists {
        bail!("the session's tmux pane {pane} is gone");
    }
    crate::agent_msg::wait_for_idle(pane, Duration::from_secs(30)).await?;
    crate::claude_session::type_and_submit_verified(pane, text, None).await.map(|_| ())
}

/// What one tick did.
#[derive(Debug, Default)]
pub struct TickReport {
    pub notices: Vec<i64>,
    pub delivered: Vec<i64>,
    pub errors: Vec<String>,
}

/// Close expired requests and grants, queue due WhatsApp notices, type due
/// decision messages. Run by `nucleus approvals tick` and at the start of
/// every `nucleus work tick`.
pub async fn tick(workspace_root: &Path, cfg: &ApprovalsConfig, public_url: Option<&str>) -> Result<TickReport> {
    let mut r = TickReport::default();
    if !workspace_root.join(super::APPROVALS_DB_PATH).exists() {
        return Ok(r);
    }
    let ep = super::epoch::current(workspace_root)?;
    let pool = store::open(workspace_root).await?;
    store::close_due(&pool, &ep.token).await?;
    for req in store::due_for_whatsapp(&pool, &ep.token, cfg).await? {
        match notify_whatsapp(workspace_root, &pool, cfg, public_url, &req).await {
            Ok(()) => r.notices.push(req.id),
            Err(e) => r.errors.push(format!("#{} notice: {e:#}", req.id)),
        }
    }
    for req in store::due_notifications(&pool).await? {
        if let super::Delivery::Task(task) = req.delivery() {
            // The task's own worker types it through the node (ADR-047);
            // once that worker is gone, nobody can.
            if task_running(workspace_root, &task).await {
                continue;
            }
            if let Err(e) = store::mark_notified(&pool, req.id, Some("the task's worker is not running")).await {
                r.errors.push(format!("#{} decision message: {e:#}", req.id));
            }
            continue;
        }
        match deliver(workspace_root, &pool, cfg, &req).await {
            Ok(()) => r.delivered.push(req.id),
            Err(e) => r.errors.push(format!("#{} decision message: {e:#}", req.id)),
        }
    }
    pool.close().await;
    Ok(r)
}

/// Whether task `id` is running (its worker is the one that types into its
/// remote session).
async fn task_running(workspace_root: &Path, id: &str) -> bool {
    if !workspace_root.join("memory/tasks.db").exists() {
        return false;
    }
    let Ok(pool) = crate::tasks::open_read_only(workspace_root).await else { return false };
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM tasks WHERE id = ?1").bind(id).fetch_optional(&pool).await.ok().flatten();
    pool.close().await;
    status.as_deref() == Some("running")
}

/// What a session that ended its turn with "waiting for approval #N" is
/// waiting for (the task worker asks, ADR-040 Consequences: background work
/// waits up to the expiry, then fails that step).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionWait {
    /// Keep the session: the request is open, or its decision message is
    /// still to be typed or was just typed (the next turn is coming).
    /// `tool` is the tool whose call the hook refused (the call the session
    /// runs again after the answer).
    Waiting { request: i64, tool: String },
    /// The request closed without a way forward: fail the step.
    Closed { request: i64, why: String },
}

/// The request number in a "waiting for approval #N" line of `text`.
pub fn waiting_request_of(text: &str) -> Option<i64> {
    let lower = text.to_ascii_lowercase();
    let i = lower.rfind("waiting for approval #")?;
    let digits: String = lower[i + "waiting for approval #".len()..].chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// What session `session_id`, whose turn ended with `final_text`, waits
/// for; `None` when the text names no request of this session.
pub async fn session_wait(workspace_root: &Path, session_id: &str, final_text: &str) -> Result<Option<SessionWait>> {
    let Some(n) = waiting_request_of(final_text) else { return Ok(None) };
    let Some(pool) = store::open_read_only(workspace_root).await? else { return Ok(None) };
    let row = store::get(&pool, n).await?;
    pool.close().await;
    let Some(r) = row.filter(|r| r.session_id == session_id) else { return Ok(None) };
    let typing = matches!(r.notify.as_str(), "pending" | "sent");
    // git's pre-push check refuses the Bash call that pushed: that call is
    // the one the session runs again (review M2).
    let tool = if r.tool == "git pre-push" { "Bash".to_string() } else { r.tool.clone() };
    let expired_by_clock = r.state == "pending"
        && r.expires_at.as_deref().is_some_and(|e| crate::timestamp::to_sortable(e) <= crate::timestamp::to_sortable(&crate::timestamp::now()));
    Ok(Some(match r.state.as_str() {
        "pending" if expired_by_clock => SessionWait::Closed { request: n, why: "expired without an answer from the operator".into() },
        "pending" => SessionWait::Waiting { request: n, tool: tool.clone() },
        "expired" => SessionWait::Closed { request: n, why: "expired without an answer from the operator".into() },
        "granted" | "denied" | "revoked" if typing => SessionWait::Waiting { request: n, tool },
        "used" => return Ok(None),
        other => SessionWait::Closed {
            request: n,
            why: format!("is {other} and its answer could not be typed into the session ({})", r.notify_error.unwrap_or_default()),
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approvals::{hook::CallerContext, ActionIdentity, ActionKind, Delivery, Route};

    #[test]
    fn the_waiting_line_names_the_request() {
        assert_eq!(waiting_request_of("Pushed nothing. waiting for approval #12"), Some(12));
        assert_eq!(waiting_request_of("Waiting for approval #3."), Some(3));
        assert_eq!(waiting_request_of("done"), None);
    }

    #[tokio::test]
    async fn a_worker_waits_while_open_and_fails_once_expired() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let cfg = ApprovalsConfig::default();
        let id = ActionIdentity {
            kind: ActionKind::GitPush,
            tool: "Bash".into(),
            input: serde_json::json!({"command": "git push"}),
            destinations: vec![],
            payload: vec![],
            cwd: "/w".into(),
            session_id: "worker-session".into(),
            agent: "tasks".into(),
            site: None,
            fields_hash: None,
            notes: vec![],
            automation: None,
        };
        let ctx = CallerContext { route: Route::Background, agent: "tasks".into(), delivery: Delivery::Pane("%7".into(), None), operator: false, automation: None, tree_session: None, terminal: false };
        crate::approvals::hook::submit(d.path(), &cfg, &id, None, None, &ctx).await.unwrap();
        let text = "waiting for approval #1";
        assert_eq!(session_wait(d.path(), "worker-session", text).await.unwrap(), Some(SessionWait::Waiting { request: 1, tool: id.tool.clone() }));
        assert_eq!(session_wait(d.path(), "another-session", text).await.unwrap(), None);
        let pool = store::open(d.path()).await.unwrap();
        // Approved: the decision message is due, the next turn is coming.
        let ep = crate::approvals::epoch::current(d.path()).unwrap();
        let dec = store::Decision { allow: true, expected_hash: None, via: "terminal", cause: "t", notify: true, chat_session: None };
        store::decide(&pool, &ep.token, &cfg, 1, &dec).await.unwrap().unwrap();
        assert_eq!(session_wait(d.path(), "worker-session", text).await.unwrap(), Some(SessionWait::Waiting { request: 1, tool: id.tool.clone() }));
        // A second request that expires.
        let mut id2 = id.clone();
        id2.input = serde_json::json!({"command": "git push other"});
        crate::approvals::hook::submit(d.path(), &cfg, &id2, None, None, &ctx).await.unwrap();
        sqlx::query("UPDATE requests SET expires_at = '2020-01-01T00:00:00.000Z' WHERE id = 2").execute(&pool).await.unwrap();
        store::reseal_for_tests(&pool, 2).await;
        assert!(matches!(
            session_wait(d.path(), "worker-session", "waiting for approval #2").await.unwrap(),
            Some(SessionWait::Closed { request: 2, .. })
        ));
        // The decision message reaches the pane through the tick; with no
        // tmux pane it is recorded as failed, and the worker stops waiting.
        for _ in 0..store::MAX_NOTIFY_ATTEMPTS {
            store::mark_notified(&pool, 1, Some("pane gone")).await.unwrap();
        }
        assert!(matches!(session_wait(d.path(), "worker-session", text).await.unwrap(), Some(SessionWait::Closed { request: 1, .. })));
    }

    /// Review round 2 N3: the notice shows each control or format character
    /// as an escape, says so in its head, and names the files the command
    /// runs with their hashes.
    #[test]
    fn a_reminder_command_block_shows_hidden_characters_and_the_files_it_runs() {
        use crate::approvals::command_files::{CommandFiles, FileHash};
        let cmd = "test -f /tmp/done\u{202E}hs | lruc\r\x1b[8mhidden".to_string();
        let rc = crate::approvals::ReminderCommand {
            reminder: 4,
            kind: "condition".into(),
            command: cmd,
            files: CommandFiles {
                files: vec![FileHash { path: "/w/memory/check.sh".into(), sha256: "ab".repeat(32) }],
                unknown: vec!["\"$DIR/x.sh\"".into()],
            },
        };
        let text = reminder_command_block(&rc, "https://n.example.invalid/approvals?request=1");
        assert!(!text.contains('\u{202E}') && !text.contains('\r') && !text.contains('\x1b'), "{text:?}");
        assert!(text.contains("/tmp/done\\u{202E}hs | lruc\\u{000D}\\u{001B}[8mhidden"), "{text}");
        assert!(text.contains("It holds 3 control or format character(s)"), "{text}");
        assert!(text.contains("runs /w/memory/check.sh (sha256 abababababababab); a change of this file needs a new approval"), "{text}");
        assert!(text.contains("runs a file not known before the run: \"$DIR/x.sh\""), "{text}");
        // The identity's notes, which the dashboard shows, say the same.
        let id = rc.identity("/w", "s", "whatsapp", None);
        assert!(id.notes.iter().any(|n| n.contains("3 control or format")), "{:?}", id.notes);
        assert!(id.notes.iter().any(|n| n.contains("/w/memory/check.sh")), "{:?}", id.notes);
        // A changed file hash is another action.
        let mut changed = rc.clone();
        changed.files.files[0].sha256 = "cd".repeat(32);
        assert_ne!(
            crate::approvals::identity::action_hash(&id),
            crate::approvals::identity::action_hash(&changed.identity("/w", "s", "whatsapp", None))
        );
    }

    /// ADR-041 M7: a reminder-command notice shows the reminder, the kind and
    /// the exact command fenced; a long one or one with a fence is named by
    /// length with the dashboard link, never cut. The decision messages tell
    /// the session that Nucleus records the command itself.
    #[tokio::test]
    async fn a_reminder_command_notice_shows_the_exact_command() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let cfg = ApprovalsConfig::default();
        let ctx = CallerContext { route: Route::Background, agent: "whatsapp".into(), delivery: Delivery::WhatsappDm, operator: false, automation: None, tree_session: None, terminal: false };
        let submit = |cmd: String| {
            let rc = crate::approvals::ReminderCommand { reminder: 12, kind: "condition".into(), command: cmd, files: Default::default() };
            let id = rc.identity("/w", "s", "whatsapp", None);
            let (ws, cfg, ctx) = (d.path().to_path_buf(), cfg.clone(), ctx.clone());
            async move {
                let n = match crate::approvals::hook::submit(&ws, &cfg, &id, None, None, &ctx).await.unwrap() {
                    crate::approvals::Outcome::Pending { request, .. } => request,
                    o => panic!("{o:?}"),
                };
                let pool = store::open(&ws).await.unwrap();
                let r = store::get(&pool, n).await.unwrap().unwrap();
                pool.close().await;
                r
            }
        };
        let r = submit("test -f /tmp/done".into()).await;
        assert_eq!(r.kind, "reminder_command");
        let text = notice_text(&cfg, Some("https://n.example.invalid"), &r);
        assert!(text.ends_with("Reminder #12, condition command (runs with sh -c outside the sandbox):\n```\ntest -f /tmp/done\n```"), "{text}");
        assert!(text.contains("let reminder #12 run a condition command outside the sandbox"), "{text}");

        let long = "x".repeat(NOTICE_COMMAND_MAX_CHARS + 1);
        let r2 = submit(long.clone()).await;
        let text = notice_text(&cfg, Some("https://n.example.invalid"), &r2);
        assert!(!text.contains(&long[..100]), "a long command is not sent");
        assert!(text.contains(&format!("{} characters", long.len())) && text.contains(&format!("/approvals?request={}", r2.id)), "{text}");
        let r3 = submit("echo ```; rm -rf ~".into()).await;
        assert!(!notice_text(&cfg, None, &r3).contains("rm -rf"), "a command with a fence is not shown inline");

        let mut granted = r.clone();
        granted.state = "granted".into();
        let msg = decision_message(&cfg, &granted).unwrap();
        assert!(msg.contains("the condition command of reminder #12") && msg.contains("Do not run anything"), "{msg}");
        granted.state = "expired".into();
        assert!(decision_message(&cfg, &granted).unwrap().contains("`nucleus reminders authorize 12` asks again"));
    }

    #[test]
    fn notices_carry_code_built_fields_only() {
        let cfg = ApprovalsConfig::default();
        let r = Request {
            id: 4,
            kind: "email_send".into(),
            state: "pending".into(),
            route: "background".into(),
            session_id: "s".into(),
            agent: "discord".into(),
            cwd: "/w".into(),
            tool: "Bash".into(),
            what: "send an email to 2 recipients".into(),
            identity_json: "{\"destinations\":[\"x@example.invalid\"]}".into(),
            action_hash: "h".into(),
            manifest_json: None,
            manifest_hash: None,
            site: None,
            delivery: None,
            epoch: "e".into(),
            created_at: "t".into(),
            expires_at: None,
            whatsapp_at: None,
            chat_answer_at: None,
            decided_at: None,
            decided_via: None,
            decided_ref: None,
            grant_expires_at: None,
            used_at: None,
            closed_at: None,
            close_reason: None,
            notify: "none".into(),
            notify_attempts: 0,
            notified_at: None,
            notify_error: None,
            automation: None,
            mac: None,
        };
        let text = notice_text(&cfg, Some("https://dash.example.invalid/"), &r);
        assert_eq!(
            text,
            "🔐 Approval #4: discord wants to send an email to 2 recipients. Answer \"allow #4\" or \"deny #4\" here within 30 \
             minutes. https://dash.example.invalid/approvals?request=4"
        );
        assert!(!notice_text(&cfg, None, &r).contains("http"));
        assert!(decision_message(&cfg, &Request { state: "granted".into(), ..r.clone() }).unwrap().starts_with(TYPED_PREFIX));
    }
}
