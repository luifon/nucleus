//! The approved object (ADR-040 §2, "The approved object").
//!
//! The operator approves the resolved action, not only the text of the tool
//! input. [`ActionIdentity`] is that resolved action; [`action_hash`] hashes
//! its canonical JSON form (keys sorted at every level), and
//! [`manifest_hash`] hashes a delete's dry-run list. Both are SHA-256, hex,
//! with a domain prefix, so neither can be confused with the other or with a
//! hash of another format. The delete guard (ADR-041) uses the same two
//! functions through the store.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The kinds of action in ADR-040 §1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    EmailSend,
    MailBulk,
    CalendarInvite,
    FormSubmit,
    GitPush,
    Delete,
    /// A shell command a reminder runs later from the minute tick, outside
    /// every sandbox: a condition watcher or a fallback (ADR-041 M7). A
    /// grant records the command in `memory/reminder-commands.db`; the
    /// tick then runs exactly that command.
    ReminderCommand,
}

impl ActionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ActionKind::EmailSend => "email_send",
            ActionKind::MailBulk => "mail_bulk",
            ActionKind::CalendarInvite => "calendar_invite",
            ActionKind::FormSubmit => "form_submit",
            ActionKind::GitPush => "git_push",
            ActionKind::Delete => "delete",
            ActionKind::ReminderCommand => "reminder_command",
        }
    }

    pub fn parse(s: &str) -> Option<ActionKind> {
        [
            ActionKind::EmailSend,
            ActionKind::MailBulk,
            ActionKind::CalendarInvite,
            ActionKind::FormSubmit,
            ActionKind::GitPush,
            ActionKind::Delete,
            ActionKind::ReminderCommand,
        ]
        .into_iter()
        .find(|k| k.as_str() == s)
    }
}

/// One part of the material payload: a body, an attachment, a file the
/// command reads. Only the hash enters the action hash; `label` says what it
/// is (a path, `body`, `stdin`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadPart {
    pub label: String,
    pub sha256: String,
    pub bytes: u64,
}

impl PayloadPart {
    pub fn of(label: impl Into<String>, data: &[u8]) -> PayloadPart {
        PayloadPart { label: label.into(), sha256: sha256_hex(data), bytes: data.len() as u64 }
    }
}

/// The resolved action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionIdentity {
    pub kind: ActionKind,
    /// The tool name (`Bash`, an MCP tool name).
    pub tool: String,
    /// The tool's full input (for Bash, the whole command).
    pub input: serde_json::Value,
    /// Every destination: recipients, invitees, the push remote and refs,
    /// the target folder or label of a bulk move.
    pub destinations: Vec<String>,
    /// The material payload, by hash.
    pub payload: Vec<PayloadPart>,
    /// The execution context.
    pub cwd: String,
    pub session_id: String,
    pub agent: String,
    /// A form submission: the page origin.
    pub site: Option<String>,
    /// A form submission: hash of the field values the submission sends.
    pub fields_hash: Option<String>,
    /// Code-written notes for the dashboard (why a delete needs the
    /// operator). Part of the hash, like everything shown.
    #[serde(default)]
    pub notes: Vec<String>,
    /// The automation the caller runs for (`reminder:<id>`), from its spawn
    /// environment; saved rules bind to it.
    #[serde(default)]
    pub automation: Option<String>,
}

impl ActionIdentity {
    /// The canonical JSON text the action hash is computed over.
    pub fn canonical_json(&self) -> String {
        let v = serde_json::to_value(self).unwrap_or(serde_json::Value::Null);
        canonical(&v)
    }

    /// One code-written phrase for the action, for WhatsApp and the
    /// interpreter: the kind and counts only, never a recipient, a subject,
    /// a body or command text.
    pub fn what(&self) -> String {
        let n = self.destinations.len();
        let plural = |n: usize, one: &str, many: &str| if n == 1 { one.to_string() } else { format!("{n} {many}") };
        match self.kind {
            ActionKind::EmailSend => format!("send an email to {}", plural(n, "1 recipient", "recipients")),
            ActionKind::MailBulk => {
                let count = self.notes.iter().find_map(|l| l.strip_prefix("messages: ")).unwrap_or("many");
                format!("move or delete {count} mail messages at once")
            }
            ActionKind::CalendarInvite => format!("invite {} to a calendar event", plural(n, "1 person", "people")),
            ActionKind::FormSubmit => match &self.site {
                Some(site) => format!("submit a form on {site}"),
                None => "submit a web form".to_string(),
            },
            ActionKind::GitPush if self.tool == ENGINEER_OUTPUT_TOOL => {
                // Both values are code-derived (the registry's `owner/repo`
                // and `gh repo view`), never model text (review N2).
                let field = |k: &str| {
                    self.input[k].as_str().map(|v| v.chars().filter(|c| !c.is_control()).take(100).collect::<String>())
                };
                format!(
                    "publish an engineer's knowledge to {} ({}) as a draft pull request",
                    field("repository").unwrap_or_else(|| "its repository".into()),
                    field("visibility").map(|v| v.to_uppercase()).unwrap_or_else(|| "visibility unknown".into())
                )
            }
            ActionKind::GitPush => "run git push".to_string(),
            ActionKind::Delete => "delete files outside its working folder".to_string(),
            ActionKind::ReminderCommand => match ReminderCommand::of(self) {
                Some(c) => format!("let reminder #{} run a {} command outside the sandbox", c.reminder, c.kind),
                None => "let a reminder run a command outside the sandbox".to_string(),
            },
        }
    }
}

/// The `tool` of an engineer's repository output (ADR-042 §3.4): Nucleus
/// code, not a session's tool call, asks the operator before it publishes.
pub const ENGINEER_OUTPUT_TOOL: &str = "nucleus-engineer-output";

/// Whether a request with `tool` may be allowed only where the operator
/// sees the repository, its visibility and the full diff: the dashboard's
/// approvals page or the terminal (review N2). A WhatsApp or chat answer
/// can deny it, never allow it.
pub fn allow_needs_dashboard(tool: &str) -> bool {
    tool == ENGINEER_OUTPUT_TOOL
}

/// Where such a request may be allowed (`Decision::via`).
pub const DASHBOARD_ONLY_VIAS: &[&str] = &["dashboard", "terminal"];

/// The tool name of a reminder-command request.
pub const REMINDER_COMMAND_TOOL: &str = "nucleus reminders";

/// What a reminder-command request approves (ADR-041 M7): reminder
/// `reminder` may run exactly `command` as its `kind` command (`condition`
/// or `fallback`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReminderCommand {
    pub reminder: i64,
    pub kind: String,
    pub command: String,
    /// The files the command runs, with their SHA-256 when the request was
    /// made ([`super::command_files`], review round 2 N3). The tick records
    /// a grant only while every file still has this hash.
    pub files: super::command_files::CommandFiles,
}

impl ReminderCommand {
    /// The identity of the request: the reminder, the kind and the command
    /// text are the tool input, so the dashboard shows the command and the
    /// action hash covers it with the caller's context.
    pub fn identity(&self, cwd: &str, session_id: &str, agent: &str, automation: Option<String>) -> ActionIdentity {
        ActionIdentity {
            kind: ActionKind::ReminderCommand,
            tool: REMINDER_COMMAND_TOOL.into(),
            input: serde_json::json!({
                "command": self.command,
                "reminder": self.reminder,
                "kind": self.kind,
                "files": self.files.files,
                "unknown": self.files.unknown,
            }),
            destinations: Vec::new(),
            payload: vec![PayloadPart::of("command", self.command.as_bytes())],
            cwd: cwd.to_string(),
            session_id: session_id.to_string(),
            agent: agent.to_string(),
            site: None,
            fields_hash: None,
            notes: {
                let mut notes = vec![format!(
                    "reminder #{}: the {} command runs with sh -c from the minute tick, outside every sandbox, as the workspace user",
                    self.reminder, self.kind
                )];
                let hidden = super::command_files::hidden_count(&self.command);
                if hidden > 0 {
                    notes.push(format!(
                        "the command holds {hidden} control or format character(s) (for example a direction override); they are shown as \\u{{…}} escapes"
                    ));
                }
                notes.extend(super::command_files::describe(&self.files));
                notes
            },
            automation,
        }
    }

    /// The reminder command an identity approves; `None` for another kind
    /// or a malformed input.
    pub fn of(id: &ActionIdentity) -> Option<ReminderCommand> {
        if id.kind != ActionKind::ReminderCommand || id.tool != REMINDER_COMMAND_TOOL {
            return None;
        }
        let reminder = id.input.get("reminder")?.as_i64()?;
        let kind = id.input.get("kind")?.as_str()?;
        if !matches!(kind, "condition" | "fallback") {
            return None;
        }
        let command = id.input.get("command")?.as_str()?.to_string();
        let files = super::command_files::CommandFiles {
            files: match id.input.get("files") {
                Some(v) => serde_json::from_value(v.clone()).ok()?,
                None => Vec::new(),
            },
            unknown: match id.input.get("unknown") {
                Some(v) => serde_json::from_value(v.clone()).ok()?,
                None => Vec::new(),
            },
        };
        Some(ReminderCommand { reminder, kind: kind.to_string(), command, files })
    }

    /// [`Self::of`] for a stored request's `identity_json`.
    pub fn of_json(identity_json: &str) -> Option<ReminderCommand> {
        Self::of(&serde_json::from_str::<ActionIdentity>(identity_json).ok()?)
    }
}

/// The action hash (ADR-040 §2).
pub fn action_hash(id: &ActionIdentity) -> String {
    sha256_hex(format!("nucleus approval action v1\n{}", id.canonical_json()).as_bytes())
}

/// The manifest hash of a delete (ADR-041 §1.5): over the sorted lines.
pub fn manifest_hash(lines: &[String]) -> String {
    let mut sorted: Vec<&str> = lines.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sha256_hex(format!("nucleus approval manifest v1\n{}", sorted.join("\n")).as_bytes())
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// JSON text with object keys sorted at every level and no insignificant
/// whitespace, whatever map order serde_json was built with.
pub fn canonical(v: &serde_json::Value) -> String {
    use serde_json::Value;
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .iter()
                .map(|k| format!("{}:{}", serde_json::to_string(k).unwrap_or_default(), canonical(&m[*k])))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(canonical).collect::<Vec<_>>().join(",")),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> ActionIdentity {
        ActionIdentity {
            kind: ActionKind::EmailSend,
            tool: "Bash".into(),
            input: serde_json::json!({"command": "sendmail -t < mail.txt", "b": 1, "a": [2, {"z": 1, "y": 2}]}),
            destinations: vec!["someone@example.invalid".into()],
            payload: vec![PayloadPart::of("mail.txt", b"hello")],
            cwd: "/w".into(),
            session_id: "s".into(),
            agent: "main".into(),
            site: None,
            fields_hash: None,
            notes: vec![],
            automation: None,
        }
    }

    #[test]
    fn a_reminder_command_identity_round_trips_and_hashes_the_command() {
        let rc = ReminderCommand { reminder: 5, kind: "fallback".into(), command: "cat /tmp/x".into(), files: Default::default() };
        let id = rc.identity("/w", "s", "main", Some("reminder:5".into()));
        assert_eq!(ActionKind::parse("reminder_command"), Some(ActionKind::ReminderCommand));
        assert_eq!(ReminderCommand::of(&id), Some(rc.clone()));
        assert_eq!(ReminderCommand::of_json(&id.canonical_json()), Some(rc.clone()));
        assert_eq!(id.what(), "let reminder #5 run a fallback command outside the sandbox");
        let other = ReminderCommand { command: "cat /tmp/y".into(), ..rc.clone() }.identity("/w", "s", "main", Some("reminder:5".into()));
        assert_ne!(action_hash(&id), action_hash(&other), "the command is in the hash");
        let other = ReminderCommand { kind: "condition".into(), ..rc.clone() }.identity("/w", "s", "main", Some("reminder:5".into()));
        assert_ne!(action_hash(&id), action_hash(&other), "the kind is in the hash");
        let mut bad = id.clone();
        bad.input["kind"] = serde_json::json!("other");
        assert_eq!(ReminderCommand::of(&bad), None);
    }

    #[test]
    fn canonical_json_sorts_keys_at_every_level() {
        let v = serde_json::json!({"b": 1, "a": {"d": [1, {"f": 1, "e": 2}], "c": "x"}});
        assert_eq!(canonical(&v), r#"{"a":{"c":"x","d":[1,{"e":2,"f":1}]},"b":1}"#);
    }

    #[test]
    fn every_field_changes_the_hash() {
        let base = action_hash(&id());
        assert_eq!(base, action_hash(&id()), "stable");
        let mut x = id();
        x.payload[0] = PayloadPart::of("mail.txt", b"hello!");
        assert_ne!(base, action_hash(&x), "payload bytes");
        let mut x = id();
        x.destinations.push("other@example.invalid".into());
        assert_ne!(base, action_hash(&x), "destinations");
        let mut x = id();
        x.session_id = "t".into();
        assert_ne!(base, action_hash(&x), "session");
        let mut x = id();
        x.cwd = "/v".into();
        assert_ne!(base, action_hash(&x), "cwd");
        let mut x = id();
        x.agent = "tasks".into();
        assert_ne!(base, action_hash(&x), "agent");
        let mut x = id();
        x.site = Some("https://a.example.invalid".into());
        assert_ne!(base, action_hash(&x), "site");
    }

    #[test]
    fn manifest_hash_ignores_order_only() {
        let a = manifest_hash(&["b".into(), "a".into()]);
        assert_eq!(a, manifest_hash(&["a".into(), "b".into()]));
        assert_ne!(a, manifest_hash(&["a".into(), "c".into()]));
    }

    #[test]
    fn what_never_carries_destinations() {
        let w = id().what();
        assert_eq!(w, "send an email to 1 recipient");
        assert!(!w.contains('@'));
    }
}
