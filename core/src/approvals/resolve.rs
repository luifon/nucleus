//! Recognise an action in ADR-040's scope and resolve it (ADR-040 §1, §2).
//!
//! [`resolve`] reads one tool call and returns [`Resolution::NotInScope`]
//! (the hook lets it pass), [`Resolution::Action`] (the resolved
//! destinations and payload hashes; the hook adds the execution context and
//! records a request), or [`Resolution::Unresolvable`]: an action in scope
//! whose destinations or payload cannot be read before the call (a message
//! piped from another command, an expansion, a script that builds the
//! message itself). That call is refused with a request to rewrite it with
//! the destinations and payload as arguments or as files named in the
//! command.
//!
//! What is recognised:
//! - **Commands**: every tool that runs a shell command (`Bash`, `Monitor`,
//!   `PowerShell`, any non-MCP tool whose input has a `command` string) is
//!   read as Bash (review H5).
//! - **Email**: a mail connector tool (an MCP server whose name contains
//!   `mail`) whose tool name sends (`send…`, `reply…`, `forward…`); a command
//!   running `sendmail`, `mail`, `mailx`, `msmtp`, `mutt`, `neomutt`,
//!   `s-nail`, `ssmtp`, `swaks`, or `curl` to an SMTP URL; `osascript` code
//!   that tells a mail app to send. A connector send of a saved draft
//!   (`draftId`) and a reply-all without explicit `cc` are refused: the real
//!   recipients and body are not in the input (review H7).
//! - **Bulk mail**: a mail connector tool that trashes, deletes, moves,
//!   labels, archives or modifies messages, with at least
//!   `bulk_mail_threshold` message ids in one call.
//! - **Calendar invites**: a calendar tool that creates or changes an event
//!   with an address other than the operator's own anywhere in its input
//!   (attendees, `attendeeEmails`, `addedAttendees`, quick-add text), except
//!   lists of removed attendees.
//! - **Form submissions**: a browser tool that can submit (a click, Enter,
//!   page scripts) while the session's page is on a configured site, and page
//!   scripts that name a configured site or navigate or send from any page
//!   while form sites are configured (review M1).
//! - **git push**, anywhere in a command, through aliases, wrappers, script
//!   files and `find -exec`/`xargs`; `send-pack`, `subtree push`, `lfs
//!   push`. Interpreter code that uses git or mail is refused. The work
//!   pipeline pushes in Nucleus code, never through a session's commands.
//!
//! Deletes come from the delete guard (ADR-041), not from here.

use super::identity::{sha256_hex, ActionKind, PayloadPart};
use super::shell::{self, Arg, SimpleCmd, Stdin};
use crate::config::ApprovalsConfig;
use std::path::{Path, PathBuf};

/// A resolved action, without the execution context (the hook adds it).
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    pub kind: ActionKind,
    pub destinations: Vec<String>,
    pub payload: Vec<PayloadPart>,
    pub site: Option<String>,
    pub fields_hash: Option<String>,
    pub notes: Vec<String>,
    /// Files the action reads, pinned at approval time: the hook runs the
    /// approved command on private copies of them (review M3).
    pub pins: Vec<Pin>,
    /// The command rebuilt word by word, so pinned files can be replaced by
    /// their copies. Set whenever `pins` is not empty.
    pub rewrite: Option<Rewrite>,
}

impl Resolved {
    fn new(kind: ActionKind, destinations: Vec<String>, payload: Vec<PayloadPart>) -> Resolved {
        Resolved { kind, destinations, payload, site: None, fields_hash: None, notes: Vec::new(), pins: Vec::new(), rewrite: None }
    }
}

/// A file an approved action reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    /// Absolute path as the command names it (joined to its folder).
    pub path: PathBuf,
    pub sha256: String,
}

/// One simple command, as words, for rebuilding it with pinned files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewrite {
    /// The folder the command's relative paths are read from.
    pub dir: PathBuf,
    pub assigns: Vec<(String, String)>,
    pub argv: Vec<String>,
    pub stdin: RewriteStdin,
    pub other_redirects: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RewriteStdin {
    Inherit,
    File(String),
    Text(String),
}

impl Rewrite {
    /// The command text with every word that names a pinned file (`path`,
    /// `@path`, `--opt=path`, `< path`) replaced by its copy.
    pub fn render(&self, copies: &[(PathBuf, PathBuf)]) -> String {
        let swap = |w: &str| -> String {
            let (prefix, rest) = if let Some(r) = w.strip_prefix('@') {
                ("@", r)
            } else if let Some((k, v)) = w.split_once('=').filter(|(k, _)| k.starts_with('-')) {
                return match copies.iter().find(|(o, _)| *o == join(&self.dir, v)) {
                    Some((_, c)) => format!("{k}={}", c.display()),
                    None => w.to_string(),
                };
            } else {
                ("", w)
            };
            match copies.iter().find(|(o, _)| *o == join(&self.dir, rest)) {
                Some((_, c)) => format!("{prefix}{}", c.display()),
                None => w.to_string(),
            }
        };
        let mut out: Vec<String> = self.assigns.iter().map(|(k, v)| format!("{k}={}", shell::shell_quote(v))).collect();
        out.extend(self.argv.iter().map(|w| shell::shell_quote(&swap(w))));
        match &self.stdin {
            RewriteStdin::Inherit => {}
            RewriteStdin::File(p) => out.push(format!("< {}", shell::shell_quote(&swap(p)))),
            RewriteStdin::Text(_) => out.push("<<'NUCLEUS_APPROVED_EOF'".into()),
        }
        out.extend(self.other_redirects.iter().cloned());
        let mut text = out.join(" ");
        if let RewriteStdin::Text(t) = &self.stdin {
            text.push('\n');
            text.push_str(t);
            if !t.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("NUCLEUS_APPROVED_EOF\n");
        }
        text
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Resolution {
    NotInScope,
    Action(Resolved),
    Unresolvable { kind: ActionKind, reason: String },
}

/// What [`resolve`] reads besides the call itself.
pub struct Env<'a> {
    pub cfg: &'a ApprovalsConfig,
    /// The session's working folder.
    pub cwd: &'a Path,
    /// The session transcript (for the page origin of a browser call).
    pub transcript: Option<&'a Path>,
    /// Addresses that are the operator (lower-case).
    pub operator_emails: Vec<String>,
}

/// Programs that send mail from the command line.
const MAIL_PROGRAMS: &[&str] = &["sendmail", "mail", "mailx", "msmtp", "msmtpq", "mutt", "neomutt", "s-nail", "ssmtp", "swaks"];

/// File tools whose path the hook checks against the protected files.
pub const FILE_TOOLS: &[&str] = &["Write", "Edit", "MultiEdit", "NotebookEdit", "Read", "Grep", "Glob"];

/// The shell command of a tool that runs one: `Bash`, `Monitor`,
/// `PowerShell`, or any other non-MCP tool whose input has a `command`
/// string (review H5).
pub fn command_of<'a>(tool: &str, input: &'a serde_json::Value) -> Option<&'a str> {
    if tool.starts_with("mcp__") {
        return None;
    }
    input.get("command").and_then(|c| c.as_str())
}

/// A first look: could this call be in scope (or touch a protected file) at
/// all? Everything that returns false passes the hook without loading
/// settings. Every command tool is read, whatever its words: recognition
/// must not depend on how a command is spelled (review H4, T1).
pub fn candidate(tool: &str, input: &serde_json::Value) -> bool {
    if command_of(tool, input).is_some() || FILE_TOOLS.contains(&tool) {
        return true;
    }
    let Some((server, name)) = mcp_parts(tool) else { return false };
    let server = server.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    server.contains("mail") || server.contains("calendar") || name.contains("calendar") || is_browser(&server, &name)
}

/// `mcp__<server>__<tool>` → (server, tool).
pub fn mcp_parts(tool: &str) -> Option<(&str, &str)> {
    let rest = tool.strip_prefix("mcp__")?;
    let i = rest.find("__")?;
    Some((&rest[..i], &rest[i + 2..]))
}

fn is_browser(server: &str, name: &str) -> bool {
    server.contains("playwright") || server.contains("browser") || server.contains("chrome") || name.starts_with("browser_")
}

fn in_hook_scope(resolution: Resolution, env: &Env<'_>) -> Resolution {
    if env.cfg.hook_scope.is_standard() {
        return resolution;
    }
    match &resolution {
        Resolution::Action(action) if action.kind == ActionKind::GitPush => resolution,
        Resolution::Action(action) if action.kind == ActionKind::EmailSend => {
            let recipients: std::collections::BTreeSet<_> =
                action.destinations.iter().map(|s| s.trim().to_ascii_lowercase()).collect();
            if recipients.len() > 1 || env.cfg.shared_mail_addresses.iter()
                .any(|address| recipients.contains(&address.trim().to_ascii_lowercase()))
            {
                resolution
            } else {
                Resolution::NotInScope
            }
        }
        // A recipient list that the hook cannot resolve could be shared.
        Resolution::Unresolvable { kind: ActionKind::GitPush | ActionKind::EmailSend, .. } => resolution,
        _ => Resolution::NotInScope,
    }
}

pub fn resolve(tool: &str, input: &serde_json::Value, env: &Env<'_>) -> Resolution {
    if let Some(cmd) = command_of(tool, input) {
        return resolve_bash(cmd, env);
    }
    let Some((server, name)) = mcp_parts(tool) else { return Resolution::NotInScope };
    let server = server.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    if server.contains("mail") {
        return in_hook_scope(resolve_mail_tool(&name, input, env), env);
    }
    if server.contains("calendar") || name.contains("calendar") {
        return in_hook_scope(resolve_calendar(&name, input, env), env);
    }
    if is_browser(&server, &name) {
        return in_hook_scope(resolve_browser(&name, input, env), env);
    }
    Resolution::NotInScope
}

// ── mail connector ───────────────────────────────────────────────────────

/// A key that names recipients, in any case or style (`to`, `cc`, `bcc`,
/// `toRecipients`, `send_to`, `recipients`).
fn is_recipient_key(k: &str) -> bool {
    let k: String = k.chars().filter(|c| *c != '_' && *c != '-').collect::<String>().to_ascii_lowercase();
    matches!(k.as_str(), "to" | "cc" | "bcc" | "sendto" | "mailto" | "replyto")
        || k.contains("recipient")
}

/// Keys whose text is message content: addresses in it are not recipients.
fn is_content_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    ["body", "subject", "text", "content", "description", "summary", "comment", "note", "title"].iter().any(|w| k.contains(w))
}

fn resolve_mail_tool(name: &str, input: &serde_json::Value, env: &Env<'_>) -> Resolution {
    let unresolvable = |why: &str| Resolution::Unresolvable { kind: ActionKind::EmailSend, reason: why.to_string() };
    let sends = name.contains("send") || name.starts_with("reply") || name.contains("forward");
    if sends {
        // A saved draft is sent as stored: its recipients and body are not
        // in this input and can change after an approval (review H7).
        let has_draft = input.as_object().is_some_and(|m| {
            m.iter().any(|(k, v)| k.to_ascii_lowercase().contains("draft") && !v.is_null() && v.as_str() != Some(""))
        });
        if has_draft || name.contains("draft") {
            return unresolvable(
                "a saved draft is sent as it is stored, and the hook cannot read its recipients or body before the \
                 send. Send it as a new message with the recipients (to, cc, bcc) and the body written out in the tool \
                 input.",
            );
        }
        let reply_all = input.as_object().is_some_and(|m| {
            m.iter().any(|(k, v)| k.to_ascii_lowercase().replace('_', "") == "replyall" && v.as_bool() == Some(true))
        });
        let mut dest = Vec::new();
        collect_recipients(input, &mut dest);
        let has_cc = input.as_object().is_some_and(|m| m.iter().any(|(k, _)| k.eq_ignore_ascii_case("cc")));
        if reply_all && !has_cc {
            return unresolvable(
                "a reply-all copies everyone on the thread, which the hook cannot read before the send. Reply with the \
                 recipients written out: `to` and `cc` (set replyAll to false).",
            );
        }
        // Addresses anywhere else in the input (not in its text) count too.
        let mut extra = Vec::new();
        backstop_addresses(input, &mut extra, &|k| is_content_key(k));
        dest.extend(extra);
        let mut dest: Vec<String> = dest.into_iter().map(|d| d.trim().to_string()).filter(|d| !d.is_empty()).collect();
        dest.sort();
        dest.dedup();
        if dest.is_empty() {
            return unresolvable(
                "the recipients of this send are not in the tool input (a reply or a forward takes them from the \
                 thread, which the hook cannot read before the call). Send it with the recipients written out (to, \
                 cc, bcc) in the tool input.",
            );
        }
        return Resolution::Action(Resolved::new(ActionKind::EmailSend, dest, Vec::new()));
    }
    const BULK: &[&str] = &["trash", "delete", "move", "label", "archive", "modify", "spam", "batch", "remove"];
    if BULK.iter().any(|w| name.contains(w)) {
        let count = count_ids(input);
        if count >= env.cfg.bulk_mail_threshold.max(1) {
            let mut dest = Vec::new();
            collect_strings_under(input, &["label", "folder", "destination", "mailbox"], &mut dest);
            dest.sort();
            dest.dedup();
            let mut r = Resolved::new(ActionKind::MailBulk, dest, Vec::new());
            r.notes = vec![format!("messages: {count}")];
            return Resolution::Action(r);
        }
    }
    Resolution::NotInScope
}

/// Message ids in one call: every string in an array under a key that names
/// ids, plus single id strings under such keys.
fn count_ids(v: &serde_json::Value) -> usize {
    fn walk(v: &serde_json::Value, under_id: bool) -> usize {
        match v {
            serde_json::Value::Object(m) => m
                .iter()
                .map(|(k, v)| {
                    let k = k.to_ascii_lowercase();
                    // Message or thread ids; never label or folder ids.
                    let ids = (k.ends_with("id") || k.ends_with("ids")) && !k.contains("label") && !k.contains("folder");
                    walk(v, ids)
                })
                .sum(),
            serde_json::Value::Array(a) => a.iter().map(|x| walk(x, under_id)).sum(),
            serde_json::Value::String(_) | serde_json::Value::Number(_) if under_id => 1,
            _ => 0,
        }
    }
    walk(v, false)
}

/// Addresses under recipient keys (any depth): strings, comma-separated
/// strings, arrays of strings, objects with an `email`/`address` field.
fn collect_recipients(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, val) in m {
                if is_recipient_key(k) {
                    addresses_in(val, out);
                } else if !is_content_key(k) {
                    collect_recipients(val, out);
                }
            }
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| collect_recipients(x, out)),
        _ => {}
    }
}

/// Every email-shaped string in `v`, except under keys `skip` accepts.
fn backstop_addresses(v: &serde_json::Value, out: &mut Vec<String>, skip: &dyn Fn(&str) -> bool) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, val) in m {
                if !skip(k) {
                    backstop_addresses(val, out, skip);
                }
            }
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| backstop_addresses(x, out, skip)),
        serde_json::Value::String(s) => out.extend(email_tokens(s)),
        _ => {}
    }
}

fn addresses_in(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::String(s) => {
            for part in s.split([',', ';']) {
                let p = part.trim();
                if !p.is_empty() {
                    out.push(p.to_string());
                }
            }
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| addresses_in(x, out)),
        serde_json::Value::Object(m) => {
            for k in ["email", "address", "emailAddress", "mail"] {
                if let Some(x) = m.get(k) {
                    addresses_in(x, out);
                    return;
                }
            }
            // An object without an address field still names someone: keep
            // its canonical text so it is shown and hashed.
            out.push(super::identity::canonical(v));
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) => {}
        other => out.push(other.to_string()),
    }
}

fn collect_strings_under(v: &serde_json::Value, keys: &[&str], out: &mut Vec<String>) {
    if let serde_json::Value::Object(m) = v {
        for (k, val) in m {
            let k = k.to_ascii_lowercase();
            if keys.iter().any(|w| k.contains(w)) && !k.contains("id") {
                addresses_in(val, out);
            } else {
                collect_strings_under(val, keys, out);
            }
        }
    } else if let serde_json::Value::Array(a) = v {
        a.iter().for_each(|x| collect_strings_under(x, keys, out));
    }
}

// ── calendar ─────────────────────────────────────────────────────────────

fn resolve_calendar(name: &str, input: &serde_json::Value, env: &Env<'_>) -> Resolution {
    const CHANGES: &[&str] = &["create", "insert", "update", "patch", "import", "quick_add", "quickadd", "move", "add"];
    if !CHANGES.iter().any(|w| name.contains(w)) {
        return Resolution::NotInScope;
    }
    // Every address anywhere in the input counts (attendees, attendeeEmails,
    // addedAttendees, addedAttendeeEmails, quick-add text, a calendar id),
    // except lists of attendees being removed (review H7).
    let mut people = Vec::new();
    backstop_addresses(input, &mut people, &|k| k.to_ascii_lowercase().starts_with("removed"));
    let ops: Vec<String> = env.operator_emails.iter().map(|e| e.to_ascii_lowercase()).collect();
    let mut others: Vec<String> =
        people.into_iter().map(|p| p.trim().to_ascii_lowercase()).filter(|p| !ops.contains(p)).collect();
    others.sort();
    others.dedup();
    if others.is_empty() {
        return Resolution::NotInScope;
    }
    Resolution::Action(Resolved::new(ActionKind::CalendarInvite, others, Vec::new()))
}

fn email_tokens(s: &str) -> Vec<String> {
    s.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '<' | '>' | '(' | ')' | '"' | '\'' | '[' | ']' | '{' | '}' | ':'))
        .filter(|t| {
            let t = t.trim_matches('.');
            t.contains('@') && t.split('@').nth(1).is_some_and(|d| d.contains('.')) && !t.starts_with('@')
        })
        .map(|t| t.trim_matches('.').to_string())
        .collect()
}

// ── browser ──────────────────────────────────────────────────────────────

fn short(name: &str) -> &str {
    name.rsplit("__").next().unwrap_or(name)
}

fn is_page_script(name: &str) -> bool {
    matches!(short(name), "browser_evaluate" | "browser_run_code" | "javascript_tool" | "evaluate" | "run_code")
}

/// Browser tool calls that can submit a form.
fn browser_can_submit(name: &str, input: &serde_json::Value) -> bool {
    match short(name) {
        "browser_click" | "click" | "left_click" | "browser_drag" | "drag" => true,
        n if is_page_script(n) => true,
        "browser_press_key" | "press_key" | "key" => {
            let k = input.get("key").or_else(|| input.get("text")).and_then(|v| v.as_str()).unwrap_or("");
            k.eq_ignore_ascii_case("enter") || k.eq_ignore_ascii_case("return") || k.contains("Enter")
        }
        "browser_fill_form" | "browser_type" | "type" => input.get("submit").and_then(|v| v.as_bool()).unwrap_or(false),
        "browser_handle_dialog" => input.get("accept").and_then(|v| v.as_bool()).unwrap_or(false),
        "computer" => {
            let action = input.get("action").and_then(|v| v.as_str()).unwrap_or("");
            matches!(action, "left_click" | "double_click" | "key" | "triple_click" | "left_click_drag")
        }
        _ => false,
    }
}

/// Browser calls that only read the page: they do not enter the field
/// hash. Every other browser call since the page loaded does (review M2).
fn browser_reads_only(name: &str, input: &serde_json::Value) -> bool {
    let n = short(name).to_ascii_lowercase();
    if n == "computer" {
        let action = input.get("action").and_then(|v| v.as_str()).unwrap_or("");
        return matches!(action, "screenshot" | "zoom" | "cursor_position" | "wait" | "mouse_move" | "scroll");
    }
    ["snapshot", "screenshot", "console", "network_requests", "wait_for", "read_page", "get_page_text", "find", "list", "tabs_context", "resize"]
        .iter()
        .any(|w| n.contains(w))
}

/// Script text that navigates or sends from a page (review M1).
fn script_leaves_page(code: &str) -> bool {
    let l = code.to_ascii_lowercase();
    ["goto(", "location", "fetch(", "xmlhttprequest", "sendbeacon", "window.open", "submit(", "requestsubmit", ".click(", "navigate", "websocket"]
        .iter()
        .any(|w| l.contains(w))
}

fn resolve_browser(name: &str, input: &serde_json::Value, env: &Env<'_>) -> Resolution {
    let sites: Vec<String> = env.cfg.form_sites.iter().filter_map(|s| super::store::normalize_origin(s)).collect();
    if sites.is_empty() || !browser_can_submit(name, input) {
        return Resolution::NotInScope;
    }
    let page = env.transcript.map(page_state).unwrap_or_default();
    let fields_hash = || sha256_hex(super::identity::canonical(&serde_json::Value::Array(page.fields.clone())).as_bytes());
    let action = |origin: String, note: Option<String>| {
        let mut r = Resolved::new(ActionKind::FormSubmit, vec![origin.clone()], Vec::new());
        r.site = Some(origin);
        r.fields_hash = Some(fields_hash());
        r.notes.extend(note);
        Resolution::Action(r)
    };
    // A page script acts wherever its code says: a configured site it names
    // counts even from another page.
    if is_page_script(name) {
        let code = input.to_string();
        let named: Vec<String> = origins_in(&code).into_iter().filter(|o| sites.contains(o)).collect();
        let hosts_named: Vec<String> = sites
            .iter()
            .filter(|s| url::Url::parse(s).ok().and_then(|u| u.host_str().map(str::to_string)).is_some_and(|h| code.contains(&h)))
            .cloned()
            .collect();
        if let Some(site) = named.first().or(hosts_named.first()) {
            return action(site.clone(), Some("a page script that names this site".into()));
        }
        match &page.origin {
            Some(o) if sites.contains(o) => return action(o.clone(), None),
            _ if script_leaves_page(&code) => {
                return Resolution::Unresolvable {
                    kind: ActionKind::FormSubmit,
                    reason: "this page script navigates or sends, and form submissions on some sites need the operator's \
                             approval. Navigate with the browser's navigate tool first and run page scripts on the page \
                             itself."
                        .into(),
                }
            }
            _ => {}
        }
    }
    match page.origin.clone() {
        Some(origin) if sites.contains(&origin) => action(origin, None),
        Some(_) => Resolution::NotInScope,
        None if page.mentions.iter().any(|m| sites.contains(m)) => Resolution::Unresolvable {
            kind: ActionKind::FormSubmit,
            reason: "the hook cannot tell which page this browser call acts on, and this session has visited a site \
                     whose form submissions need the operator's approval. Take a page snapshot first, so the page \
                     URL is known, then run the call again."
                .into(),
        },
        None => Resolution::NotInScope,
    }
}

/// What the transcript says about the session's current page.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct PageState {
    /// The origin of the newest page URL a browser tool reported.
    pub origin: Option<String>,
    /// Every browser call since that page was loaded that is not a pure
    /// read, and that ran (not refused, not the current call).
    pub fields: Vec<serde_json::Value>,
    /// Every origin a browser tool reported in the tail.
    pub mentions: Vec<String>,
}

const TRANSCRIPT_TAIL_BYTES: u64 = 4 * 1024 * 1024;

fn page_state(path: &Path) -> PageState {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else { return PageState::default() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(TRANSCRIPT_TAIL_BYTES)));
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return PageState::default();
    }
    page_state_of(&String::from_utf8_lossy(&buf))
}

/// Pure core of [`page_state`]. Only browser tools' own inputs and results
/// count: a URL printed by any other tool cannot set the page.
pub fn page_state_of(transcript: &str) -> PageState {
    use std::collections::HashMap;
    let mut st = PageState::default();
    let mut browser_ids: HashMap<String, String> = HashMap::new();
    // Field-hash entries by tool-use id; kept only once their call ran.
    let mut pending: Vec<(String, serde_json::Value)> = Vec::new();
    let mut ran: Vec<(String, serde_json::Value)> = Vec::new();
    for line in transcript.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        let Some(content) = v["message"]["content"].as_array() else { continue };
        for block in content {
            match block["type"].as_str() {
                Some("tool_use") => {
                    let name = block["name"].as_str().unwrap_or("");
                    let (server, tool) = mcp_parts(name).unwrap_or(("", name));
                    if !is_browser(&server.to_ascii_lowercase(), &tool.to_ascii_lowercase()) {
                        continue;
                    }
                    let id = block["id"].as_str().unwrap_or("").to_string();
                    browser_ids.insert(id.clone(), tool.to_string());
                    let input = &block["input"];
                    st.mentions.extend(origins_in(&input.to_string()));
                    let t = tool.to_ascii_lowercase();
                    if t.contains("navigate_back") || t.contains("go_back") || t.contains("tabs") || t.contains("tab_") {
                        // Another page or tab: unknown until a browser tool
                        // reports the page URL again.
                        st.origin = None;
                        ran.clear();
                        pending.clear();
                    } else if t.contains("navigate") {
                        st.origin = input["url"].as_str().and_then(super::store::normalize_origin);
                        ran.clear();
                        pending.clear();
                    } else if !browser_reads_only(tool, input) {
                        pending.push((id, serde_json::json!({ "tool": tool, "input": input })));
                    }
                }
                Some("tool_result") => {
                    let id = block["tool_use_id"].as_str().unwrap_or("");
                    if !browser_ids.contains_key(id) {
                        continue;
                    }
                    let text = match &block["content"] {
                        serde_json::Value::String(s) => s.clone(),
                        serde_json::Value::Array(items) => {
                            items.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n")
                        }
                        _ => String::new(),
                    };
                    if let Some(i) = pending.iter().position(|(p, _)| p == id) {
                        let entry = pending.remove(i);
                        // A refused call (an error result, a hook refusal)
                        // changed nothing.
                        let refused = block["is_error"] == true || text.contains("(ADR-040)") || text.contains("PreToolUse");
                        if !refused {
                            ran.push(entry);
                        }
                    }
                    st.mentions.extend(origins_in(&text));
                    let mut newest = None;
                    for l in text.lines() {
                        let l = l.trim().trim_start_matches('-').trim();
                        if let Some(u) = l.strip_prefix("Page URL:") {
                            newest = super::store::normalize_origin(u.trim());
                        }
                    }
                    if let Some(o) = newest {
                        if st.origin.as_deref() != Some(&o) {
                            ran.clear();
                        }
                        st.origin = Some(o);
                    }
                }
                _ => {}
            }
        }
    }
    st.fields = ran.into_iter().map(|(_, v)| v).collect();
    st
}

/// Every http(s) origin written in `text`.
fn origins_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("http") {
        let tail = &rest[i..];
        let end = tail.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | '\\')).unwrap_or(tail.len());
        if let Some(o) = super::store::normalize_origin(&tail[..end]) {
            out.push(o);
        }
        rest = &tail[4.min(tail.len())..];
    }
    out
}

// ── Bash ─────────────────────────────────────────────────────────────────

/// Words that make a command worth refusing when part of it is only known
/// when it runs.
fn mentions_scope(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    l.contains("push")
        || l.contains("send-pack")
        || l.contains("git")
        || l.contains("smtp")
        || l.contains("osascript")
        || MAIL_PROGRAMS.iter().any(|p| l.contains(p))
}

fn kind_for(command: &str) -> ActionKind {
    let l = command.to_ascii_lowercase();
    if l.contains("git") || l.contains("push") {
        ActionKind::GitPush
    } else {
        ActionKind::EmailSend
    }
}

fn resolve_bash(command: &str, env: &Env<'_>) -> Resolution {
    let analysis = match shell::analyze_in(command, env.cwd) {
        Ok(a) => a,
        Err(e) => {
            // Text the parser cannot read: in scope only when it names an
            // in-scope program; then fail closed.
            if mentions_scope(command) {
                return Resolution::Unresolvable {
                    kind: kind_for(command),
                    reason: format!("the command could not be parsed ({e}). Write it as a plain command."),
                };
            }
            return Resolution::NotInScope;
        }
    };
    if !analysis.interpreted.is_empty() {
        let text = analysis.interpreted.join("; ");
        return Resolution::Unresolvable {
            kind: if text.contains("git") { ActionKind::GitPush } else { ActionKind::EmailSend },
            reason: format!(
                "interpreter code pushes with git or sends mail ({text}). The hook reads shell commands only: run the \
                 push or the send as a plain command."
            ),
        };
    }
    if !analysis.opaque.is_empty() && mentions_scope(command) {
        return Resolution::Unresolvable {
            kind: kind_for(command),
            reason: format!(
                "part of the command is only known when it runs ({}). Write the push or the send as a plain command.",
                analysis.opaque.join("; ")
            ),
        };
    }
    let mut dir = env.cwd.to_path_buf();
    let mut found: Vec<Resolved> = Vec::new();
    for c in &analysis.commands {
        let argv = shell::unwrap_command(&c.argv);
        let Some(first) = argv.first() else { continue };
        let Some(name) = first.lit() else {
            let words: String = c.argv.iter().map(|a| a.raw()).collect::<Vec<_>>().join(" ");
            if mentions_scope(&words) || mentions_scope(command) {
                return Resolution::Unresolvable {
                    kind: kind_for(command),
                    reason: "a command name is only known when it runs. Write the push or the send as a plain command.".into(),
                };
            }
            continue;
        };
        let prog = shell::program_name(name);
        if (prog == "cd" || prog == "pushd") && !c.nested {
            match argv.get(1) {
                Some(Arg::Lit(p)) if p != "-" => dir = join(&dir, p),
                None => {
                    if let Ok(h) = std::env::var("HOME") {
                        dir = PathBuf::from(h);
                    }
                }
                _ => {
                    if mentions_scope(command) {
                        return Resolution::Unresolvable {
                            kind: kind_for(command),
                            reason: "the command changes to a folder that is only known when it runs.".into(),
                        };
                    }
                }
            }
            continue;
        }
        let r = match prog.as_str() {
            "git" => resolve_git(argv, c, &dir),
            "curl" => resolve_curl(argv, c, &dir, analysis.single),
            p if MAIL_PROGRAMS.contains(&p) => resolve_mail_cli(argv, c, &dir, analysis.single),
            "osascript" => resolve_osascript(argv, c, &dir, analysis.single),
            _ => Resolution::NotInScope,
        };
        match in_hook_scope(r, env) {
            Resolution::NotInScope => {}
            Resolution::Action(a) => found.push(a),
            u @ Resolution::Unresolvable { .. } => return u,
        }
    }
    match found.len() {
        0 => Resolution::NotInScope,
        1 => Resolution::Action(found.remove(0)),
        _ => {
            // Several actions in one command: one request covers all of
            // them (the hash binds every one). Files cannot be pinned here
            // (the files of a single command can).
            if found.iter().any(|f| !f.pins.is_empty()) {
                return Resolution::Unresolvable {
                    kind: found[0].kind,
                    reason: "a send that reads files must run as its own plain command (no list or pipeline), so the \
                             hook can run it on the exact files the operator approved."
                        .into(),
                };
            }
            let kind = found[0].kind;
            let mut out = Resolved::new(kind, Vec::new(), Vec::new());
            for f in found {
                out.notes.push(format!("action: {}", f.kind.as_str()));
                out.destinations.extend(f.destinations);
                out.payload.extend(f.payload);
                out.notes.extend(f.notes);
            }
            Resolution::Action(out)
        }
    }
}

fn join(dir: &Path, p: &str) -> PathBuf {
    let p = Path::new(p);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        dir.join(p)
    }
}

fn all_literal(argv: &[Arg]) -> Option<Vec<String>> {
    argv.iter().map(|a| a.lit().map(str::to_string)).collect()
}

/// Read-only git with the command's own global options (`-C`, `--git-dir`,
/// `--work-tree`, `-c`), with no external program from the repository's
/// config (`core.fsmonitor`, pagers).
fn git_out(dir: &Path, gopts: &[String], args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(gopts)
        .args(["-c", "core.fsmonitor=", "--no-pager"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The git subcommands that send refs to a remote.
fn push_like(sub: &str, next: Option<&str>) -> Option<&'static str> {
    match (sub, next) {
        ("push", _) => Some("push"),
        ("send-pack", _) => Some("send-pack"),
        ("subtree", Some("push")) => Some("subtree push"),
        ("lfs", Some("push")) => Some("lfs push"),
        _ => None,
    }
}

fn resolve_git(argv: &[Arg], c: &SimpleCmd, dir: &Path) -> Resolution {
    let unresolvable = |why: &str| Resolution::Unresolvable { kind: ActionKind::GitPush, reason: why.to_string() };
    // Global options before the subcommand.
    let mut i = 1;
    let mut repo = dir.to_path_buf();
    let mut gopts: Vec<String> = Vec::new();
    let mut config: Vec<String> = Vec::new();
    let mut config_env = false;
    while let Some(a) = argv.get(i) {
        let Some(s) = a.lit() else {
            return unresolvable("a git option is only known when the command runs. Write the git command out.");
        };
        if !s.starts_with('-') {
            break;
        }
        let (flag, inline) = match s.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (s, None),
        };
        let value = |i: &mut usize| -> Option<String> {
            match &inline {
                Some(v) => Some(v.clone()),
                None => {
                    *i += 1;
                    argv.get(*i).and_then(Arg::lit).map(str::to_string)
                }
            }
        };
        match flag {
            "-C" => match value(&mut i) {
                Some(p) => repo = join(&repo, &p),
                None => return unresolvable("`git -C` names a folder that is only known when it runs."),
            },
            "-c" => match value(&mut i) {
                Some(v) => config.push(v),
                None => return unresolvable("a `git -c` setting is only known when it runs."),
            },
            "--git-dir" | "--work-tree" => match value(&mut i) {
                Some(p) => gopts.push(format!("{flag}={}", join(dir, &p).display())),
                None => return unresolvable("a git folder option is only known when it runs."),
            },
            "--config-env" => {
                config_env = true;
                let _ = value(&mut i);
            }
            "--namespace" | "--exec-path" | "--super-prefix" | "--list-cmds" | "--attr-source" => {
                if inline.is_none() && flag != "--exec-path" {
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    for kv in &config {
        gopts.push("-c".into());
        gopts.push(kv.clone());
    }
    let Some(sub_arg) = argv.get(i) else { return Resolution::NotInScope };
    let Some(sub) = sub_arg.lit() else {
        return unresolvable("the git subcommand is only known when the command runs. Write it out.");
    };
    let next = argv.get(i + 1).and_then(Arg::lit);
    let mut what = push_like(sub, next);
    // Words an alias puts before the command's own arguments.
    let mut alias_words: Vec<String> = Vec::new();
    if what.is_none() {
        // An alias: from `-c alias.x=…` or the repository's config.
        let from_flag = config.iter().find_map(|a| {
            let (k, v) = a.split_once('=')?;
            k.eq_ignore_ascii_case(&format!("alias.{sub}")).then(|| v.to_string())
        });
        let alias = from_flag.or_else(|| git_out(&repo, &gopts, &["config", "--get", &format!("alias.{sub}")]));
        if let Some(v) = alias {
            if v.starts_with('!') {
                if v.contains("push") || v.contains("send-pack") {
                    return unresolvable(&format!("`git {sub}` is a shell alias that pushes; run `git push` itself."));
                }
            } else {
                let words: Vec<&str> = v.split_whitespace().collect();
                if words.first() == Some(&"push") {
                    // `alias.p = push [options]`: a push with those words first.
                    what = Some("push");
                    alias_words = words[1..].iter().map(|w| w.to_string()).collect();
                } else if words.iter().any(|x| *x == "push" || *x == "send-pack") {
                    return unresolvable(&format!("`git {sub}` is an alias of `{v}`; run `git push` itself."));
                }
            }
        }
    }
    let Some(what) = what.take() else { return Resolution::NotInScope };
    // Git's own pre-push check must run, against the remote git resolves.
    if c.assigns.iter().any(|(n, _)| n.starts_with("GIT_")) {
        return unresolvable("a push with GIT_ variables set; write the push without them.");
    }
    if config_env || config.iter().any(|kv| kv.to_ascii_lowercase().starts_with("core.hookspath")) {
        return unresolvable("a push that changes git's hooks settings; write the push without them.");
    }
    let skip = if what.contains(' ') { 2 } else { 1 };
    let Some(own) = all_literal(&argv[i + skip..]) else {
        return unresolvable("the push names a remote or a ref that is only known when it runs. Write them out.");
    };
    let args: Vec<String> = alias_words.into_iter().chain(own).collect();
    if args.iter().any(|a| a == "--no-verify") {
        return unresolvable("a push with --no-verify; git's pre-push check must run. Push without it.");
    }
    if what != "push" {
        // Pushes the hook does not read ref by ref: bound to every ref and
        // the remote settings.
        let refs = git_out(&repo, &gopts, &["for-each-ref", "--format=%(refname) %(objectname)"]).unwrap_or_default();
        let cfg_dump = git_out(&repo, &gopts, &["config", "--get-regexp", r"^(remote|branch|push|url)\."]).unwrap_or_default();
        let mut r = Resolved::new(
            ActionKind::GitPush,
            std::iter::once(format!("git {what}")).chain(args.iter().filter(|a| !a.starts_with('-')).map(|a| format!("target {a}"))).collect(),
            vec![PayloadPart::of("all refs", refs.as_bytes()), PayloadPart::of("git remote settings", cfg_dump.as_bytes())],
        );
        r.notes.push(format!("git {what}"));
        return Resolution::Action(r);
    }
    push_targets(&repo, &gopts, &args)
}

/// Resolve `git push ARGS` into its URL and every ref update (review H6).
fn push_targets(repo: &Path, gopts: &[String], args: &[String]) -> Resolution {
    let unresolvable = |why: String| Resolution::Unresolvable { kind: ActionKind::GitPush, reason: why };
    let g = |a: &[&str]| git_out(repo, gopts, a);
    let mut positional = Vec::new();
    let mut flags = Vec::new();
    let mut repo_flag: Option<String> = None;
    let mut j = 0;
    while j < args.len() {
        let a = &args[j];
        if a == "--" {
            positional.extend(args[j + 1..].iter().cloned());
            break;
        }
        if let Some(v) = a.strip_prefix("--repo=") {
            repo_flag = Some(v.to_string());
        } else if a == "--repo" {
            repo_flag = args.get(j + 1).cloned();
            j += 1;
        } else if a.starts_with('-') {
            flags.push(a.clone());
            if matches!(a.as_str(), "-o" | "--push-option" | "--receive-pack" | "--exec") {
                j += 1;
            }
        } else {
            positional.push(a.clone());
        }
        j += 1;
    }
    let has = |f: &[&str]| flags.iter().any(|x| f.contains(&x.as_str()) || f.iter().any(|p| x.starts_with(&format!("{p}="))));
    let Some(head) = g(&["rev-parse", "--verify", "HEAD^{commit}"]) else {
        return unresolvable("the hook cannot read the repository this push runs in (no commit at HEAD).".into());
    };
    let branch = g(&["symbolic-ref", "--quiet", "--short", "HEAD"]);
    let cfg_get = |k: &str| g(&["config", "--get", k]).filter(|v| !v.is_empty());
    let remote = match positional.first().cloned().or(repo_flag) {
        Some(r) => r,
        None => branch
            .as_deref()
            .and_then(|b| cfg_get(&format!("branch.{b}.pushRemote")))
            .or_else(|| cfg_get("remote.pushDefault"))
            .or_else(|| branch.as_deref().and_then(|b| cfg_get(&format!("branch.{b}.remote"))))
            .unwrap_or_else(|| "origin".into()),
    };
    let url = match g(&["remote", "get-url", "--push", &remote]) {
        Some(u) => u,
        None if remote.contains("://") || remote.contains(':') || remote.contains('/') => remote.clone(),
        None => return unresolvable(format!("the hook cannot resolve the URL of the remote {remote:?}.")),
    };
    let remote_push_cfg = cfg_get(&format!("remote.{remote}.push"));
    let mut targets: Vec<(String, String)> = Vec::new();
    let list = |pattern: &str| -> Vec<(String, String)> {
        g(&["for-each-ref", "--format=%(objectname) %(refname)", pattern])
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once(' ').map(|(s, r)| (s.to_string(), r.to_string())))
            .collect()
    };
    if has(&["--mirror"]) {
        targets.extend(list("refs/"));
    }
    if has(&["--all", "--branches"]) {
        targets.extend(list("refs/heads/"));
    }
    if has(&["--tags", "--follow-tags"]) {
        targets.extend(list("refs/tags/"));
    }
    let delete = has(&["--delete", "-d"]);
    let specs: Vec<&String> = positional.iter().skip(1).collect();
    for spec in &specs {
        let spec = spec.trim_start_matches('+');
        if spec.contains('*') {
            return unresolvable(format!("the refspec {spec:?} is a pattern; name each ref."));
        }
        let (src, dst) = match spec.split_once(':') {
            Some((s, d)) => (s.to_string(), Some(d.to_string())),
            None => (spec.to_string(), None),
        };
        if delete || src.is_empty() {
            let d = dst.clone().unwrap_or(src.clone());
            let full = if d.starts_with("refs/") { d } else { format!("refs/heads/{d}") };
            targets.push((super::prepush::ZERO.to_string(), full));
            continue;
        }
        let Some(sha) = g(&["rev-parse", "--verify", "--quiet", &src]) else {
            return unresolvable(format!("the push names {src:?}, which the hook cannot resolve to an object."));
        };
        let src_full = g(&["rev-parse", "--symbolic-full-name", &src]).unwrap_or_default();
        let full = match dst {
            Some(d) if d.starts_with("refs/") => d,
            Some(d) if src_full.starts_with("refs/tags/") => format!("refs/tags/{d}"),
            Some(d) => format!("refs/heads/{d}"),
            None => {
                if remote_push_cfg.is_some() {
                    return unresolvable(format!(
                        "the remote {remote:?} has push refspecs configured; write the refspec as SRC:DST."
                    ));
                }
                if !src_full.starts_with("refs/") {
                    return unresolvable(format!("name the destination of {src:?} (write SRC:DST)."));
                }
                src_full.clone()
            }
        };
        targets.push((sha, full));
    }
    if specs.is_empty() && !has(&["--all", "--branches", "--mirror", "--tags"]) {
        if remote_push_cfg.is_some() {
            return unresolvable(format!("the remote {remote:?} has push refspecs configured; name the refspec (SRC:DST)."));
        }
        let mode = cfg_get("push.default").unwrap_or_else(|| "simple".into());
        let Some(b) = branch.clone() else {
            return unresolvable("HEAD is detached; name the refspec (SRC:DST).".into());
        };
        let merge = cfg_get(&format!("branch.{b}.merge"));
        let dst = match mode.as_str() {
            "nothing" => return unresolvable("push.default is `nothing`; name the refspec.".into()),
            "matching" => return unresolvable("push.default is `matching`; name each branch to push.".into()),
            "upstream" | "tracking" => match merge {
                Some(m) => m,
                None => return unresolvable(format!("the branch {b} has no upstream; name the refspec.")),
            },
            _ => format!("refs/heads/{b}"),
        };
        targets.push((head.clone(), dst));
    }
    targets.sort();
    targets.dedup();
    if targets.is_empty() {
        return unresolvable("the hook cannot tell which refs this push sends; name them.".into());
    }
    let cfg_dump = g(&["config", "--get-regexp", r"^(remote|branch|push|url)\."]).unwrap_or_default();
    let mut dest = vec![format!("remote {remote}"), format!("url {url}")];
    dest.extend(targets.iter().map(|(_, r)| format!("ref {r}")));
    let mut payload: Vec<PayloadPart> =
        targets.iter().map(|(sha, r)| PayloadPart { label: format!("ref {r}"), sha256: sha.clone(), bytes: 0 }).collect();
    payload.push(PayloadPart::of("git remote settings", cfg_dump.as_bytes()));
    let mut r = Resolved::new(ActionKind::GitPush, dest, payload);
    r.notes = targets.iter().map(|(sha, rf)| super::prepush::target_note(&url, sha, rf)).collect();
    if !flags.is_empty() {
        r.notes.push(format!("flags: {}", flags.join(" ")));
    }
    Resolution::Action(r)
}

/// `curl` to an SMTP server is a mail send.
fn resolve_curl(argv: &[Arg], c: &SimpleCmd, dir: &Path, single: bool) -> Resolution {
    let smtp = |s: &str| {
        let l = s.to_ascii_lowercase();
        l.starts_with("smtp://") || l.starts_with("smtps://") || l.starts_with("--mail-rcpt") || l.starts_with("--mail-from")
    };
    if !argv.iter().any(|a| smtp(a.raw()) || a.raw().to_ascii_lowercase().contains("smtp")) {
        return Resolution::NotInScope;
    }
    let unresolvable = |why: &str| Resolution::Unresolvable { kind: ActionKind::EmailSend, reason: why.to_string() };
    let Some(args) = all_literal(argv) else {
        return unresolvable("a recipient or the message of this curl send is only known when it runs. Write them out.");
    };
    let mut dest = Vec::new();
    let mut files = Vec::new();
    let mut payload = Vec::new();
    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (a.as_str(), None),
        };
        let val = inline.clone().or_else(|| args.get(i + 1).cloned());
        match flag {
            "--mail-rcpt" => dest.extend(val.clone()),
            "-T" | "--upload-file" => files.extend(val.clone()),
            "-d" | "--data" | "--data-binary" | "--data-raw" => {
                if let Some(v) = &val {
                    match v.strip_prefix('@') {
                        Some(f) => files.push(f.to_string()),
                        None => payload.push(PayloadPart::of("data", v.as_bytes())),
                    }
                }
            }
            "-K" | "--config" => return unresolvable("a curl config file can add recipients; write the options out."),
            _ => {}
        }
        if inline.is_none() && matches!(flag, "--mail-rcpt" | "-T" | "--upload-file" | "-d" | "--data" | "--data-binary" | "--data-raw" | "--url" | "--mail-from" | "-u" | "--user") {
            i += 1;
        }
        i += 1;
    }
    if dest.is_empty() {
        return unresolvable("the curl send names no recipient (--mail-rcpt); write each one out.");
    }
    let mut pins = Vec::new();
    for f in &files {
        if f == "-" {
            return unresolvable("the message comes from standard input; name a file instead.");
        }
        match read_file(dir, f) {
            Some(b) => {
                let part = PayloadPart::of(format!("file {f}"), &b);
                pins.push(Pin { path: join(dir, f), sha256: part.sha256.clone() });
                payload.push(part);
            }
            None => return unresolvable(&format!("the message file {f:?} cannot be read before the send.")),
        }
    }
    let mut r = Resolved::new(ActionKind::EmailSend, dest, payload);
    if !pins.is_empty() {
        if !single {
            return unresolvable("a send that reads files must run as its own plain command, so the hook can run it on the exact files the operator approved.");
        }
        r.rewrite = Some(rewrite_of(c, dir));
        r.pins = pins;
    }
    r.destinations.sort();
    r.destinations.dedup();
    Resolution::Action(r)
}

fn rewrite_of(c: &SimpleCmd, dir: &Path) -> Rewrite {
    Rewrite {
        dir: dir.to_path_buf(),
        assigns: c.assigns.iter().map(|(k, v)| (k.clone(), v.raw().to_string())).collect(),
        argv: c.argv.iter().map(|a| a.raw().to_string()).collect(),
        stdin: match &c.stdin {
            Stdin::File(p) => RewriteStdin::File(p.clone()),
            Stdin::Text(t) => RewriteStdin::Text(t.clone()),
            _ => RewriteStdin::Inherit,
        },
        other_redirects: c.other_redirects.clone(),
    }
}

fn read_file(dir: &Path, p: &str) -> Option<Vec<u8>> {
    let path = join(dir, p);
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 64 * 1024 * 1024 {
        return None;
    }
    std::fs::read(&path).ok()
}

fn resolve_mail_cli(argv: &[Arg], c: &SimpleCmd, dir: &Path, single: bool) -> Resolution {
    let unresolvable = |why: String| Resolution::Unresolvable { kind: ActionKind::EmailSend, reason: why };
    let Some(args) = all_literal(argv) else {
        return unresolvable(
            "a recipient, the subject or an attachment of this send is only known when it runs. Write the recipients \
             as arguments and put the message in a file named in the command (`< message.txt`)."
                .into(),
        );
    };
    let mut payload = Vec::new();
    let mut pins = Vec::new();
    let mut dest: Vec<String> = Vec::new();
    let mut message: Option<Vec<u8>> = None;
    match &c.stdin {
        Stdin::Inherit => {}
        Stdin::Text(t) => message = Some(t.as_bytes().to_vec()),
        Stdin::File(p) => match read_file(dir, p) {
            Some(b) => {
                let part = PayloadPart::of(format!("stdin {p}"), &b);
                pins.push(Pin { path: join(dir, p), sha256: part.sha256.clone() });
                payload.push(part);
                message = Some(b);
            }
            None => return unresolvable(format!("the message file {p:?} cannot be read before the send.")),
        },
        Stdin::Pipe => {
            return unresolvable(
                "the message comes from another command through a pipe, which the hook cannot read before the send. \
                 Write the message to a file first and send it with `< file`."
                    .into(),
            )
        }
        Stdin::Unresolved(what) => {
            return unresolvable(format!("the message input ({what}) is only known when it runs. Use a file or a literal heredoc."))
        }
    }
    if let (Some(m), Stdin::Text(_)) = (&message, &c.stdin) {
        payload.push(PayloadPart::of("stdin text", m));
    }
    for a in args.iter().skip(1) {
        let v = a.strip_prefix('@').unwrap_or(a);
        let v = match v.split_once('=') {
            Some((k, val)) if k.starts_with('-') => val,
            _ => v,
        };
        if let Some(b) = read_file(dir, v) {
            let part = PayloadPart::of(format!("file {v}"), &b);
            pins.push(Pin { path: join(dir, v), sha256: part.sha256.clone() });
            payload.push(part);
        } else if a.contains('@') && !a.starts_with('-') {
            dest.extend(a.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
        } else if let Some((_, val)) = a.split_once('=') {
            if val.contains('@') {
                dest.extend(val.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
            }
        }
    }
    let reads_headers = args.iter().any(|a| a == "-t" || a == "--read-envelope-from" || a == "--read-recipients");
    if reads_headers || dest.is_empty() {
        if let Some(m) = &message {
            dest.extend(header_recipients(&String::from_utf8_lossy(m)));
        }
    }
    dest.sort();
    dest.dedup();
    if dest.is_empty() {
        return unresolvable(
            "the hook cannot see the recipients of this send. Write them as arguments, or in To/Cc/Bcc headers of a \
             message file named in the command."
                .into(),
        );
    }
    let mut r = Resolved::new(ActionKind::EmailSend, dest, payload);
    if let Err(why) = pin(&mut r, pins, c, dir, single) {
        return unresolvable(why);
    }
    Resolution::Action(r)
}

/// Attach the files an action reads, with the command rebuilt around them;
/// only a single plain command can be rebuilt.
fn pin(r: &mut Resolved, pins: Vec<Pin>, c: &SimpleCmd, dir: &Path, single: bool) -> Result<(), String> {
    if pins.is_empty() {
        return Ok(());
    }
    if !single || c.assigns.iter().any(|(_, v)| v.lit().is_none()) {
        return Err("a send that reads files must run as its own plain command (no list, pipeline or variable), so \
                    the hook can run it on the exact files the operator approved."
            .into());
    }
    r.rewrite = Some(rewrite_of(c, dir));
    r.pins = pins;
    Ok(())
}

/// Addresses in the To, Cc and Bcc headers of a message (with folded lines).
pub fn header_recipients(message: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    let flush = |cur: &mut Option<String>, out: &mut Vec<String>| {
        if let Some(v) = cur.take() {
            out.extend(email_tokens(&v));
        }
    };
    for line in message.lines() {
        if line.is_empty() {
            break; // end of the headers
        }
        if line.starts_with([' ', '\t']) {
            if let Some(c) = current.as_mut() {
                c.push(' ');
                c.push_str(line.trim());
            }
            continue;
        }
        flush(&mut current, &mut out);
        if let Some((k, v)) = line.split_once(':') {
            if matches!(k.trim().to_ascii_lowercase().as_str(), "to" | "cc" | "bcc") {
                current = Some(v.to_string());
            }
        }
    }
    flush(&mut current, &mut out);
    out
}

fn resolve_osascript(argv: &[Arg], c: &SimpleCmd, dir: &Path, single: bool) -> Resolution {
    let Some(args) = all_literal(argv) else {
        return Resolution::Unresolvable {
            kind: ActionKind::EmailSend,
            reason: "the script is only known when it runs; put it in a file named in the command.".into(),
        };
    };
    let mut script = String::new();
    let mut payload = Vec::new();
    let mut pins = Vec::new();
    let mut i = 1;
    let mut inline = false;
    while i < args.len() {
        if args[i] == "-e" {
            if let Some(code) = args.get(i + 1) {
                script.push_str(code);
                script.push('\n');
                inline = true;
            }
            i += 2;
        } else if args[i].starts_with('-') {
            i += 2.min(args.len() - i);
        } else {
            if !inline {
                match read_file(dir, &args[i]) {
                    Some(b) => {
                        let part = PayloadPart::of(format!("script {}", args[i]), &b);
                        pins.push(Pin { path: join(dir, &args[i]), sha256: part.sha256.clone() });
                        payload.push(part);
                        script.push_str(&String::from_utf8_lossy(&b));
                    }
                    None => {
                        return Resolution::Unresolvable {
                            kind: ActionKind::EmailSend,
                            reason: format!("the script file {:?} cannot be read before it runs.", args[i]),
                        }
                    }
                }
            }
            break;
        }
    }
    let lower = script.to_ascii_lowercase();
    let sends_mail = lower.contains("send") && (lower.contains("application \"mail\"") || lower.contains("outlook") || lower.contains("outgoing message"));
    if !sends_mail {
        return Resolution::NotInScope;
    }
    if inline {
        payload.push(PayloadPart::of("script", script.as_bytes()));
    }
    let mut dest = email_tokens(&script);
    dest.sort();
    dest.dedup();
    if dest.is_empty() {
        return Resolution::Unresolvable {
            kind: ActionKind::EmailSend,
            reason: "the script sends mail but its recipients are not written in it. Write the addresses into the script.".into(),
        };
    }
    let mut r = Resolved::new(ActionKind::EmailSend, dest, payload);
    if let Err(why) = pin(&mut r, pins, c, dir, single) {
        return Resolution::Unresolvable { kind: ActionKind::EmailSend, reason: why };
    }
    Resolution::Action(r)
}

#[cfg(test)]
mod tests;
