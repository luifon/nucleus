//! The approval hook (ADR-040 §2): `nucleus approvals hook`, wired as a
//! Claude Code `PreToolUse` and `UserPromptSubmit` hook in the user-level
//! settings, so it runs in every session on the machine, bots included.
//!
//! **PreToolUse.** A call outside the scope passes at once ([`resolve::candidate`]
//! needs no settings). A call in scope is resolved; a call that cannot be
//! resolved is refused with a rewrite request; a resolved call goes to the
//! store, which allows it (a grant for exactly this action, used once, or a
//! saved rule) or records a request and refuses it with "end your turn with
//! `waiting for approval #N`". Any error after the call was found in scope
//! refuses the call (fail closed).
//!
//! **Answers in an interactive session's chat.** The operator answers a
//! request of his own session in its chat: `allow #N` or `deny #N`. The
//! answer counts only as it is recorded in the session transcript, as an
//! operator prompt (not a tool result, not a message Nucleus or an agent
//! typed), and is read by the `PreToolUse` hook at the next attempt: the
//! first operator prompt after the request decides it. Any other prompt ends
//! the request (ADR-040 §5). The `UserPromptSubmit` hook only ends requests
//! early, records that an answer came (so the WhatsApp escalation stops) and
//! gives the session a code-written note; it never grants.

use super::identity::{action_hash, ActionIdentity};
use super::resolve::{self, Resolution};
use super::store::{self, NewAttempt, Outcome};
use super::{epoch, route, Delivery, Route};
use crate::caller::{self, Role};
use crate::config::ApprovalsConfig;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// What Claude Code sends a hook on stdin (the fields used here).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct HookInput {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub transcript_path: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub hook_event_name: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_input: Option<serde_json::Value>,
    #[serde(default)]
    pub prompt: Option<String>,
}

/// What the hook answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// Nothing to say: the normal permission flow continues.
    Pass,
    /// Refuse the tool call with this reason (shown to the session).
    Deny(String),
    /// A note added to the session's context (UserPromptSubmit).
    Context(String),
}

impl Reply {
    /// The JSON Claude Code reads from the hook's stdout; `None` for
    /// [`Reply::Pass`].
    pub fn to_json(&self, event: &str) -> Option<String> {
        let v = match self {
            Reply::Pass => return None,
            Reply::Deny(reason) => serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": reason,
                }
            }),
            Reply::Context(text) => serde_json::json!({
                "hookSpecificOutput": { "hookEventName": event, "additionalContext": text }
            }),
        };
        Some(v.to_string())
    }
}

/// Who is calling, decided from the process tree ([`crate::caller`]).
#[derive(Debug, Clone)]
pub struct CallerContext {
    pub route: Route,
    /// The registry agent (`main` for the operator's own sessions).
    pub agent: String,
    pub delivery: Delivery,
    /// True for an interactive session the operator works in.
    pub operator: bool,
}

impl CallerContext {
    /// The context of this process's caller. `TMUX_PANE` (inherited from the
    /// session's pane) is where a decision message is typed.
    pub async fn detect(workspace_root: &Path) -> Result<CallerContext> {
        let c = caller::detect(workspace_root).await?;
        let pane = std::env::var("TMUX_PANE").ok().filter(|p| p.starts_with('%'));
        Ok(Self::from_role(&c.role, c.agent.as_deref(), pane))
    }

    pub fn from_role(role: &Role, agent: Option<&str>, pane: Option<String>) -> CallerContext {
        let pane_delivery = pane.map(Delivery::Pane).unwrap_or(Delivery::None);
        match role {
            Role::Operator => CallerContext {
                route: Route::Chat,
                agent: agent.unwrap_or(crate::agent_msg::OPERATOR_SENDER).to_string(),
                delivery: pane_delivery,
                operator: true,
            },
            Role::Chat { origin, .. } if origin == "whatsapp-dm" => CallerContext {
                route: Route::Background,
                agent: agent.unwrap_or("whatsapp").to_string(),
                delivery: Delivery::WhatsappDm,
                operator: false,
            },
            // The turn engine owns the other chat windows (ADR-033): nothing
            // is typed into them.
            Role::Chat { .. } | Role::UnscopedChat => CallerContext {
                route: Route::Background,
                agent: agent.unwrap_or("whatsapp").to_string(),
                delivery: Delivery::None,
                operator: false,
            },
            Role::Worker { .. } => CallerContext {
                route: Route::Background,
                agent: agent.unwrap_or(crate::tasks::TASKS_AGENT_LABEL).to_string(),
                delivery: pane_delivery,
                operator: false,
            },
            Role::Session { kind } => CallerContext {
                route: Route::Background,
                agent: agent.unwrap_or(kind).to_string(),
                delivery: pane_delivery,
                operator: false,
            },
            Role::Detached | Role::Unknown(_) => CallerContext {
                route: Route::Background,
                agent: agent.unwrap_or("unknown").to_string(),
                delivery: Delivery::None,
                operator: false,
            },
        }
    }
}

/// Settings the hook needs; loaded only for a call that may be in scope.
#[derive(Debug, Clone)]
pub struct HookSettings {
    pub cfg: ApprovalsConfig,
    pub public_url: Option<String>,
    pub operator_emails: Vec<String>,
}

impl HookSettings {
    pub fn from_settings(s: &crate::config::Settings) -> HookSettings {
        let mut emails = s.approvals.operator_emails.clone();
        for e in [&s.gmail.personal_email, &s.gmail.account] {
            if !e.trim().is_empty() {
                emails.push(e.trim().to_string());
            }
        }
        HookSettings { cfg: s.approvals.clone(), public_url: s.public_urls.nucleus.clone(), operator_emails: emails }
    }
}

/// Record an attempt and decide it; queue the WhatsApp notice of a new
/// background request.
pub async fn submit(
    workspace_root: &Path,
    cfg: &ApprovalsConfig,
    identity: &ActionIdentity,
    manifest: Option<&[String]>,
    carried: Option<i64>,
    ctx: &CallerContext,
) -> Result<Outcome> {
    submit_with(workspace_root, cfg, None, identity, manifest, carried, ctx).await
}

async fn submit_with(
    workspace_root: &Path,
    cfg: &ApprovalsConfig,
    public_url: Option<&str>,
    identity: &ActionIdentity,
    manifest: Option<&[String]>,
    carried: Option<i64>,
    ctx: &CallerContext,
) -> Result<Outcome> {
    let ep = epoch::current(workspace_root)?;
    let pool = store::open(workspace_root).await?;
    let attempt = NewAttempt { identity, manifest, route: ctx.route, delivery: ctx.delivery.clone(), carried };
    let outcome = store::submit(&pool, &ep.token, cfg, &attempt).await?;
    if let Outcome::Pending { request, created: true } = outcome {
        if ctx.route == Route::Background {
            if let Some(req) = store::get(&pool, request).await? {
                if let Err(e) = route::notify_whatsapp(workspace_root, &pool, cfg, public_url, &req).await {
                    // The tick retries a notice that was not queued.
                    tracing::warn!(request, err = %format!("{e:#}"), "approvals: queuing the WhatsApp notice failed");
                }
            }
        }
    }
    pool.close().await;
    Ok(outcome)
}

/// The PreToolUse hook for one call that [`resolve::candidate`] accepted.
pub async fn pre_tool_use(workspace_root: &Path, hs: &HookSettings, input: &HookInput, ctx: &CallerContext) -> Reply {
    let tool = input.tool_name.as_deref().unwrap_or("");
    let null = serde_json::Value::Null;
    let tool_input = input.tool_input.as_ref().unwrap_or(&null);
    let cwd = PathBuf::from(input.cwd.clone().unwrap_or_else(|| ".".into()));
    let transcript = input.transcript_path.as_deref().map(PathBuf::from);
    let env = resolve::Env { cfg: &hs.cfg, cwd: &cwd, transcript: transcript.as_deref(), operator_emails: hs.operator_emails.clone() };
    let resolved = match resolve::resolve(tool, tool_input, &env) {
        Resolution::NotInScope => return Reply::Pass,
        Resolution::Unresolvable { kind, reason } => {
            return Reply::Deny(format!(
                "This action ({}) needs the operator's approval (ADR-040), and the approval hook cannot resolve it: \
                 {reason} The action was not run and no request was recorded.",
                kind.as_str()
            ))
        }
        Resolution::Action(r) => r,
    };
    let identity = ActionIdentity {
        kind: resolved.kind,
        tool: tool.to_string(),
        input: tool_input.clone(),
        destinations: resolved.destinations,
        payload: resolved.payload,
        cwd: cwd.to_string_lossy().to_string(),
        session_id: input.session_id.clone().unwrap_or_default(),
        agent: ctx.agent.clone(),
        site: resolved.site,
        fields_hash: resolved.fields_hash,
        notes: resolved.notes,
    };
    match decide_attempt(workspace_root, hs, &identity, transcript.as_deref(), ctx).await {
        Ok(reply) => reply,
        Err(e) => Reply::Deny(format!(
            "This action ({}) needs the operator's approval (ADR-040), and the approval check failed: {e:#}. The action \
             was not run.",
            identity.kind.as_str()
        )),
    }
}

async fn decide_attempt(
    workspace_root: &Path,
    hs: &HookSettings,
    identity: &ActionIdentity,
    transcript: Option<&Path>,
    ctx: &CallerContext,
) -> Result<Reply> {
    if ctx.route == Route::Chat && !identity.session_id.is_empty() {
        if let Some(t) = transcript {
            apply_chat_answers(workspace_root, &hs.cfg, identity, t).await?;
        }
    }
    let outcome = submit_with(workspace_root, &hs.cfg, hs.public_url.as_deref(), identity, None, None, ctx).await?;
    Ok(match outcome {
        Outcome::Granted { .. } => Reply::Pass,
        Outcome::Refused { reason, .. } => Reply::Deny(reason),
        Outcome::Pending { request, .. } => Reply::Deny(pending_text(&hs.cfg, identity, request, ctx.route)),
    })
}

/// The refusal text of a waiting request.
pub fn pending_text(cfg: &ApprovalsConfig, identity: &ActionIdentity, n: i64, route: Route) -> String {
    let wait = super::waiting_line(n);
    match route {
        Route::Chat => {
            let mut details = String::new();
            if !identity.destinations.is_empty() {
                details.push_str(&format!("\nDestinations: {}", identity.destinations.join(", ")));
            }
            for p in &identity.payload {
                details.push_str(&format!("\nPayload: {} (sha256 {})", p.label, &p.sha256[..p.sha256.len().min(12)]));
            }
            format!(
                "Approval needed (ADR-040): request #{n}, {what}.{details}\nThe operator answers in this chat with \
                 \"allow #{n}\" or \"deny #{n}\"; without an answer here it also goes to WhatsApp after {m} minutes. \
                 End your turn now with exactly: {wait}\nDo not retry the action and do not work around it. After the \
                 operator allows it, run exactly the same action again, unchanged; any change makes it a new request.",
                what = identity.what(),
                m = cfg.chat_whatsapp_after_minutes,
            )
        }
        Route::Background => format!(
            "Approval needed (ADR-040): request #{n}, {what}. The operator was asked on WhatsApp and on the dashboard; \
             the request expires after {m} minutes without an answer. End your turn now with exactly: {wait}\nDo not \
             retry the action and do not work around it. Nucleus types the operator's answer into this session; after \
             an approval, run exactly the same action again, unchanged; any change makes it a new request.",
            what = identity.what(),
            m = cfg.background_expiry_minutes,
        ),
    }
}

/// An operator answer typed in an interactive session's chat.
pub fn parse_chat_answer(text: &str) -> Option<(bool, i64)> {
    let t = text.trim().trim_end_matches(['.', '!']).trim();
    let mut parts = t.split_whitespace();
    let verb = parts.next()?.to_ascii_lowercase();
    let num = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let allow = match verb.as_str() {
        "allow" | "approve" => true,
        "deny" => false,
        _ => return None,
    };
    let n: i64 = num.strip_prefix('#').unwrap_or(num).parse().ok()?;
    (n > 0).then_some((allow, n))
}

/// One operator prompt of a transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorPrompt {
    pub at: String,
    pub uuid: String,
    pub text: String,
}

/// The operator prompts of a transcript, in order: user records with typed
/// text, not meta records, not tool results, not agent messages or Nucleus
/// approval messages.
pub fn operator_prompts_of(transcript: &str) -> Vec<OperatorPrompt> {
    let mut out = Vec::new();
    for line in transcript.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if v["type"] != "user" || v["isMeta"] == true {
            continue;
        }
        let text = match &v["message"]["content"] {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Array(items) => {
                if items.iter().any(|b| b["type"] == "tool_result") {
                    continue;
                }
                items.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n")
            }
            _ => continue,
        };
        let trimmed = text.trim_start();
        if trimmed.starts_with("[agent-msg") || trimmed.starts_with(route::TYPED_PREFIX) {
            continue;
        }
        out.push(OperatorPrompt {
            at: v["timestamp"].as_str().unwrap_or("").to_string(),
            uuid: v["uuid"].as_str().unwrap_or("").to_string(),
            text,
        });
    }
    out
}

fn read_tail(path: &Path) -> Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(8 * 1024 * 1024)))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).to_string())
}

/// Decide the pending chat requests of this session for this action from
/// the transcript: the first operator prompt after a request decides it
/// (`allow #N` grants, `deny #N` denies, anything else ends it). An allow
/// older than `grant_minutes` ends the request instead.
async fn apply_chat_answers(workspace_root: &Path, cfg: &ApprovalsConfig, identity: &ActionIdentity, transcript: &Path) -> Result<()> {
    if !workspace_root.join(super::APPROVALS_DB_PATH).exists() {
        return Ok(());
    }
    let ep = epoch::current(workspace_root)?;
    let pool = store::open(workspace_root).await?;
    let hash = action_hash(identity);
    let waiting: Vec<store::Request> = store::for_session(&pool, &identity.session_id)
        .await?
        .into_iter()
        .filter(|r| r.state == "pending" && r.route == "chat" && r.action_hash == hash && r.epoch == ep.token)
        .collect();
    if waiting.is_empty() {
        pool.close().await;
        return Ok(());
    }
    let prompts = operator_prompts_of(&read_tail(transcript)?);
    let now = chrono::Utc::now();
    for r in waiting {
        let created = crate::timestamp::to_sortable(&r.created_at);
        let Some(first) = prompts.iter().find(|p| !p.at.is_empty() && crate::timestamp::to_sortable(&p.at) > created) else {
            continue;
        };
        let cause = format!("chat:{}:{}", identity.session_id, if first.uuid.is_empty() { &first.at } else { &first.uuid });
        match parse_chat_answer(&first.text) {
            Some((allow, n)) if n == r.id => {
                let age = chrono::DateTime::parse_from_rfc3339(&first.at)
                    .map(|t| (now - t.with_timezone(&chrono::Utc)).num_seconds())
                    .unwrap_or(i64::MAX);
                if allow && age > cfg.grant_minutes as i64 * 60 {
                    store::end_chat_requests(&pool, &identity.session_id, None).await?;
                    continue;
                }
                let d = store::Decision { allow, expected_hash: Some(&hash), via: "chat", cause: &cause, notify: false };
                let _ = store::decide(&pool, &ep.token, cfg, r.id, &d).await?;
            }
            _ => {
                // A new message that is not this request's answer ends it.
                store::end_chat_requests(&pool, &identity.session_id, None).await?;
            }
        }
    }
    pool.close().await;
    Ok(())
}

/// The UserPromptSubmit hook: only for the operator's interactive sessions.
pub async fn user_prompt_submit(workspace_root: &Path, cfg: &ApprovalsConfig, input: &HookInput, ctx: &CallerContext) -> Result<Reply> {
    if !cfg.enabled || !ctx.operator {
        return Ok(Reply::Pass);
    }
    let Some(session) = input.session_id.as_deref().filter(|s| !s.is_empty()) else { return Ok(Reply::Pass) };
    if !workspace_root.join(super::APPROVALS_DB_PATH).exists() {
        return Ok(Reply::Pass);
    }
    let prompt = input.prompt.clone().unwrap_or_default();
    let trimmed = prompt.trim_start();
    if trimmed.starts_with("[agent-msg") || trimmed.starts_with(route::TYPED_PREFIX) {
        return Ok(Reply::Pass);
    }
    let pool = store::open(workspace_root).await?;
    let reply = match parse_chat_answer(&prompt) {
        Some((allow, n)) => {
            let ended = store::end_chat_requests(&pool, session, Some(n)).await?;
            let known = store::mark_chat_answer(&pool, session, n).await?;
            if known && !allow {
                // A denial needs no proof: it can only stop an action.
                let ep = epoch::current(workspace_root)?;
                let cause = format!("chat-prompt:{session}:{n}");
                let d = store::Decision { allow: false, expected_hash: None, via: "chat", cause: &cause, notify: false };
                let _ = store::decide(&pool, &ep.token, cfg, n, &d).await?;
            }
            let mut note = if !known {
                format!("There is no request #{n} of this session waiting for an answer.")
            } else if allow {
                format!(
                    "The operator answered allow #{n}. Run exactly the same action again now, unchanged; the approval hook \
                     reads the answer from this chat and allows it once."
                )
            } else {
                format!("The operator denied request #{n}. Do not run that action; stop or choose another path.")
            };
            if !ended.is_empty() {
                note.push_str(&format!(" {}", ended_note(&ended)));
            }
            Reply::Context(note)
        }
        None => {
            let ended = store::end_chat_requests(&pool, session, None).await?;
            if ended.is_empty() {
                Reply::Pass
            } else {
                Reply::Context(ended_note(&ended))
            }
        }
    };
    pool.close().await;
    Ok(reply)
}

fn ended_note(ended: &[i64]) -> String {
    let list: Vec<String> = ended.iter().map(|n| format!("#{n}")).collect();
    format!(
        "Approval request(s) {} ended because the operator sent a new message. If the action is still needed, run it \
         again to create a new request.",
        list.join(", ")
    )
}

#[cfg(test)]
mod tests;
