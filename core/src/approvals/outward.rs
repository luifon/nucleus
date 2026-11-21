//! ADR-049 S3 fix round, S3-01: the outward tool calls of a session Nucleus
//! started. The approvals hook sees every tool call; before one this
//! classification marks as outward it takes a permit of the send gate for
//! the call's maximum, and without one it refuses the call with a
//! code-owned text. Reads are not gated. The operator's own sessions stay
//! under ruling D-S3.1 (not gated).
//!
//! The outward classes:
//! - **connector**: a tool of a mail, calendar, drive, docs, chat or
//!   messaging connector whose name is not a read (get, list, search, read,
//!   query, find, fetch, download, view, describe, suggest, export);
//! - **browser**: a browser action that can submit or change a page's
//!   state (click, type, fill, select, upload, drag, press a key, evaluate or
//!   run code);
//! - **send script**: the WhatsApp send scripts (`send.ts`, `ack.ts`,
//!   `enqueue-media.ts`), from a session's shell;
//! - **git push** and **gh write** from a session's shell: long acts.

use std::time::Duration;

use super::resolve::{command_of, mcp_parts};

/// One outward class and its maximum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outward {
    pub class: &'static str,
    /// A long act (a git push, a gh write): its maximum is
    /// [`LONG_TOOL_MAX`]; an ordinary act's is `[swarm] act_max`.
    pub long: bool,
    /// The key of a long act's request (the tool and its input).
    pub key: String,
}

/// The maximum of a long tool call (git push, gh write), as the code's own.
pub const LONG_TOOL_MAX: Duration = crate::config::SWARM_LONG_ACT_MAX;

const CONNECTOR_SERVERS: &[&str] = &["mail", "gmail", "calendar", "drive", "docs", "sheets", "slides", "chat", "slack", "discord", "whatsapp", "telegram", "notion", "linear", "github", "jira"];
const READ_VERBS: &[&str] = &["get", "list", "search", "read", "query", "find", "fetch", "download", "view", "describe", "suggest", "export", "guide"];
const BROWSER_ACTS: &[&str] = &["click", "type", "fill", "select", "upload", "drag", "drop", "press", "evaluate", "run_code", "handle_dialog", "hover"];

/// The outward class of a tool call, or `None` for a read or a local call.
pub fn classify(tool: &str, input: &serde_json::Value) -> Option<Outward> {
    let key = || format!("{tool}:{}", serde_json::to_string(input).unwrap_or_default());
    if let Some((server, name)) = mcp_parts(tool) {
        let (s, n) = (server.to_ascii_lowercase(), name.to_ascii_lowercase());
        let browser = s.contains("playwright") || s.contains("browser") || s.contains("chrome") || n.starts_with("browser_");
        if browser {
            return BROWSER_ACTS.iter().any(|a| n.contains(a)).then(|| Outward { class: "browser", long: false, key: key() });
        }
        if CONNECTOR_SERVERS.iter().any(|c| s.contains(c)) {
            let first = n.split(['_', '-']).next().unwrap_or("");
            return (!READ_VERBS.contains(&first)).then(|| Outward { class: "connector", long: false, key: key() });
        }
        return None;
    }
    let cmd = command_of(tool, input)?;
    let words: Vec<String> = cmd.split_whitespace().map(|w| w.trim_matches(|c| c == '"' || c == '\'').to_string()).collect();
    for (i, w) in words.iter().enumerate() {
        let base = std::path::Path::new(w).file_name().and_then(|n| n.to_str()).unwrap_or(w);
        if ["send.ts", "ack.ts", "enqueue-media.ts"].contains(&base) {
            return Some(Outward { class: "send script", long: false, key: key() });
        }
        if base == "git" && words[i + 1..].iter().find(|a| !a.starts_with('-')).is_some_and(|s| s == "push") {
            return Some(Outward { class: "git push", long: true, key: key() });
        }
        if base == "gh" {
            let rest: Vec<String> = words[i + 1..].iter().take_while(|a| !matches!(a.as_str(), "&&" | "||" | ";" | "|")).cloned().collect();
            if !crate::work::github::gh_is_read(&rest) {
                return Some(Outward { class: "gh write", long: true, key: key() });
            }
        }
    }
    None
}

/// The code-owned refusal (ruling on S3-01).
pub const WAITS_TEXT: &str = "not the primary now: this action waits";

/// The hook's check for a session Nucleus started: `Some(refusal)` when the
/// call is outward and the send gate gives no permit for its maximum.
pub fn refusal(ws: &std::path::Path, tool: &str, input: &serde_json::Value) -> Option<String> {
    use crate::swarm::gate::{act, act_long, Action, ActionKind};
    let o = classify(tool, input)?;
    let r = if o.long {
        act_long(ws, &Action { kind: ActionKind::SessionToolCall, max: LONG_TOOL_MAX }, &o.key).map(|_| ())
    } else {
        let max = crate::swarm::role::Local::load(ws).ok().and_then(|l| l.cfg.timing().ok()).map(|t| t.act_max).unwrap_or(Duration::from_secs(40));
        act(ws, &Action { kind: ActionKind::SessionToolCall, max }).map(|_| ())
    };
    r.err().map(|e| format!("{WAITS_TEXT} ({}: {e:#})", o.class))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_outward_classes() {
        let c = |t: &str, i: serde_json::Value| classify(t, &i).map(|o| (o.class, o.long));
        assert_eq!(c("mcp__claude_ai_Gmail__send_message", json!({})), Some(("connector", false)));
        assert_eq!(c("mcp__claude_ai_Google_Calendar__create_event", json!({})), Some(("connector", false)));
        assert_eq!(c("mcp__claude_ai_Google_Drive__share_file", json!({})), Some(("connector", false)));
        assert_eq!(c("mcp__claude_ai_Gmail__search_threads", json!({})), None, "a read");
        assert_eq!(c("mcp__claude_ai_Google_Calendar__list_events", json!({})), None);
        assert_eq!(c("mcp__playwright__browser_click", json!({})), Some(("browser", false)));
        assert_eq!(c("mcp__playwright__browser_snapshot", json!({})), None);
        assert_eq!(c("Bash", json!({"command": "node messaging/whatsapp/dist/send.ts --to x"})), Some(("send script", false)));
        assert_eq!(c("Bash", json!({"command": "git push origin main"})), Some(("git push", true)));
        assert_eq!(c("Bash", json!({"command": "gh pr create --title x"})), Some(("gh write", true)));
        assert_eq!(c("Bash", json!({"command": "gh pr view 3"})), None);
        assert_eq!(c("Bash", json!({"command": "git status"})), None);
        assert_eq!(c("Read", json!({"file_path": "x"})), None);
    }
}
