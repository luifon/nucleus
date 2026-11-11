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
//! - **Email**: a mail connector tool (an MCP server whose name contains
//!   `mail`) whose tool name sends (`send…`, `reply…`, `forward…`); a Bash
//!   command running `sendmail`, `mail`, `mailx`, `msmtp`, `mutt`,
//!   `neomutt`, `s-nail`, `ssmtp` or `swaks`; `osascript` code that tells a
//!   mail app to send.
//! - **Bulk mail**: a mail connector tool that trashes, deletes, moves,
//!   labels, archives or modifies messages, with at least
//!   `bulk_mail_threshold` message ids in one call.
//! - **Calendar invites**: a calendar tool that creates or changes an event
//!   with an attendee other than the operator's own addresses.
//! - **Form submissions**: a browser tool that can submit (a click, Enter,
//!   page scripts) while the session's page is on a configured site.
//! - **git push**, anywhere in a Bash command (the work pipeline pushes in
//!   Nucleus code, never through a session's Bash).
//!
//! Deletes come from the delete guard (ADR-041), not from here.

use super::identity::{sha256_hex, ActionKind, PayloadPart};
use super::shell::{self, Arg, Stdin};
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

/// A cheap first look: could this call be in scope at all? Everything that
/// returns false passes the hook without loading settings.
pub fn candidate(tool: &str, input: &serde_json::Value) -> bool {
    if tool == "Bash" {
        let cmd = input.get("command").and_then(|c| c.as_str()).unwrap_or("");
        let lower = cmd.to_ascii_lowercase();
        return lower.contains("push")
            || lower.contains("mail")
            || lower.contains("msmtp")
            || lower.contains("mutt")
            || lower.contains("swaks")
            || lower.contains("osascript")
            || lower.contains("eval")
            || lower.contains("alias")
            || lower.contains(" -c");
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

pub fn resolve(tool: &str, input: &serde_json::Value, env: &Env<'_>) -> Resolution {
    if tool == "Bash" {
        let cmd = input.get("command").and_then(|c| c.as_str()).unwrap_or("");
        return resolve_bash(cmd, env);
    }
    let Some((server, name)) = mcp_parts(tool) else { return Resolution::NotInScope };
    let server = server.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    if server.contains("mail") {
        return resolve_mail_tool(&name, input, env);
    }
    if server.contains("calendar") || name.contains("calendar") {
        return resolve_calendar(&name, input, env);
    }
    if is_browser(&server, &name) {
        return resolve_browser(&name, input, env);
    }
    Resolution::NotInScope
}

// ── mail connector ───────────────────────────────────────────────────────

fn resolve_mail_tool(name: &str, input: &serde_json::Value, env: &Env<'_>) -> Resolution {
    let sends = name.contains("send") || name.starts_with("reply") || name.contains("forward");
    if sends && !name.contains("draft") || name == "send_draft" || name.ends_with("send_draft") {
        let mut dest = Vec::new();
        collect_addresses(input, &["to", "cc", "bcc", "recipient", "recipients"], &mut dest);
        dest.sort();
        dest.dedup();
        if dest.is_empty() {
            return Resolution::Unresolvable {
                kind: ActionKind::EmailSend,
                reason: "the recipients of this send are not in the tool input (a reply or a saved draft takes them from \
                         the thread or the draft, which the hook cannot read before the call). Send it with the \
                         recipients written out (to, cc, bcc) in the tool input."
                    .into(),
            };
        }
        return Resolution::Action(Resolved {
            kind: ActionKind::EmailSend,
            destinations: dest,
            payload: Vec::new(),
            site: None,
            fields_hash: None,
            notes: Vec::new(),
        });
    }
    const BULK: &[&str] = &["trash", "delete", "move", "label", "archive", "modify", "spam", "batch", "remove"];
    if BULK.iter().any(|w| name.contains(w)) {
        let count = count_ids(input);
        if count >= env.cfg.bulk_mail_threshold.max(1) {
            let mut dest = Vec::new();
            collect_strings_under(input, &["label", "folder", "destination", "mailbox"], &mut dest);
            dest.sort();
            dest.dedup();
            return Resolution::Action(Resolved {
                kind: ActionKind::MailBulk,
                destinations: dest,
                payload: Vec::new(),
                site: None,
                fields_hash: None,
                notes: vec![format!("messages: {count}")],
            });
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

/// Addresses under keys in `keys` (any depth): strings, comma-separated
/// strings, arrays of strings, objects with an `email`/`address` field.
fn collect_addresses(v: &serde_json::Value, keys: &[&str], out: &mut Vec<String>) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, val) in m {
                let k = k.to_ascii_lowercase();
                if keys.iter().any(|w| k == *w || k.starts_with(&format!("{w}_")) || k.ends_with(&format!("_{w}"))) {
                    addresses_in(val, out);
                } else {
                    collect_addresses(val, keys, out);
                }
            }
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| collect_addresses(x, keys, out)),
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
        serde_json::Value::Null => {}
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
    let mut people = Vec::new();
    collect_addresses(input, &["attendees", "attendee", "guests", "guest", "invitees", "invitee", "add_attendees"], &mut people);
    if name.contains("quick") {
        // Quick-add text can name guests; every address in it counts.
        let mut texts = Vec::new();
        collect_strings_under(input, &["text"], &mut texts);
        for t in texts {
            people.extend(email_tokens(&t));
        }
    }
    let ops: Vec<String> = env.operator_emails.iter().map(|e| e.to_ascii_lowercase()).collect();
    let mut others: Vec<String> = people.into_iter().filter(|p| !ops.contains(&p.trim().to_ascii_lowercase())).collect();
    others.sort();
    others.dedup();
    if others.is_empty() {
        return Resolution::NotInScope;
    }
    Resolution::Action(Resolved {
        kind: ActionKind::CalendarInvite,
        destinations: others,
        payload: Vec::new(),
        site: None,
        fields_hash: None,
        notes: Vec::new(),
    })
}

fn email_tokens(s: &str) -> Vec<String> {
    s.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '<' | '>' | '(' | ')' | '"' | '\''))
        .filter(|t| {
            let t = t.trim_matches('.');
            t.contains('@') && t.split('@').nth(1).is_some_and(|d| d.contains('.'))
        })
        .map(|t| t.trim_matches('.').to_string())
        .collect()
}

// ── browser ──────────────────────────────────────────────────────────────

/// Browser tool calls that can submit a form.
fn browser_can_submit(name: &str, input: &serde_json::Value) -> bool {
    let n = name.rsplit("__").next().unwrap_or(name);
    match n {
        "browser_click" | "click" | "left_click" | "browser_evaluate" | "browser_run_code" | "javascript_tool" | "evaluate" => true,
        "browser_press_key" | "press_key" | "key" => {
            let k = input.get("key").or_else(|| input.get("text")).and_then(|v| v.as_str()).unwrap_or("");
            k.eq_ignore_ascii_case("enter") || k.eq_ignore_ascii_case("return") || k.contains("Enter")
        }
        "browser_fill_form" | "browser_type" | "type" => input.get("submit").and_then(|v| v.as_bool()).unwrap_or(false),
        "computer" => {
            let action = input.get("action").and_then(|v| v.as_str()).unwrap_or("");
            matches!(action, "left_click" | "double_click" | "key" | "triple_click")
        }
        _ => false,
    }
}

/// Browser tool calls that set field values.
fn browser_sets_fields(name: &str) -> bool {
    let n = name.rsplit("__").next().unwrap_or(name);
    matches!(n, "browser_type" | "browser_fill_form" | "browser_select_option" | "form_input" | "type" | "browser_file_upload")
}

fn resolve_browser(name: &str, input: &serde_json::Value, env: &Env<'_>) -> Resolution {
    let sites: Vec<String> = env.cfg.form_sites.iter().filter_map(|s| super::store::normalize_origin(s)).collect();
    if sites.is_empty() || !browser_can_submit(name, input) {
        return Resolution::NotInScope;
    }
    let page = env.transcript.map(page_state).unwrap_or_default();
    match page.origin {
        Some(origin) if sites.contains(&origin) => {
            let fields_hash = sha256_hex(super::identity::canonical(&serde_json::Value::Array(page.fields)).as_bytes());
            Resolution::Action(Resolved {
                kind: ActionKind::FormSubmit,
                destinations: vec![origin.clone()],
                payload: Vec::new(),
                site: Some(origin),
                fields_hash: Some(fields_hash),
                notes: Vec::new(),
            })
        }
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
    /// The field-setting tool inputs since that page was loaded.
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
                    if let Some(id) = block["id"].as_str() {
                        browser_ids.insert(id.to_string(), tool.to_string());
                    }
                    let input = &block["input"];
                    st.mentions.extend(origins_in(&input.to_string()));
                    let t = tool.to_ascii_lowercase();
                    if t.contains("navigate_back") || t.contains("go_back") || t.contains("tabs") || t.contains("tab_") {
                        // Another page or tab: unknown until a browser tool
                        // reports the page URL again.
                        st.origin = None;
                        st.fields.clear();
                    } else if t.contains("navigate") {
                        st.origin = input["url"].as_str().and_then(super::store::normalize_origin);
                        st.fields.clear();
                    } else if browser_sets_fields(tool) {
                        st.fields.push(serde_json::json!({ "tool": tool, "input": input }));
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
                            st.fields.clear();
                        }
                        st.origin = Some(o);
                    }
                }
                _ => {}
            }
        }
    }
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

fn resolve_bash(command: &str, env: &Env<'_>) -> Resolution {
    let analysis = match shell::analyze(command) {
        Ok(a) => a,
        Err(e) => {
            // Text the parser cannot read: in scope only when it names an
            // in-scope program; then fail closed.
            let lower = command.to_ascii_lowercase();
            if lower.contains("push") || MAIL_PROGRAMS.iter().any(|p| lower.contains(p)) {
                return Resolution::Unresolvable {
                    kind: if lower.contains("push") { ActionKind::GitPush } else { ActionKind::EmailSend },
                    reason: format!("the command could not be parsed ({e}). Write it as a plain command."),
                };
            }
            return Resolution::NotInScope;
        }
    };
    let mentions_scope = |s: &str| {
        let l = s.to_ascii_lowercase();
        l.contains("push") || MAIL_PROGRAMS.iter().any(|p| l.contains(p)) || l.contains("osascript")
    };
    if !analysis.opaque.is_empty() && mentions_scope(command) {
        return Resolution::Unresolvable {
            kind: if command.contains("push") { ActionKind::GitPush } else { ActionKind::EmailSend },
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
            if mentions_scope(command) {
                return Resolution::Unresolvable {
                    kind: ActionKind::GitPush,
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
                            kind: ActionKind::GitPush,
                            reason: "the command changes to a folder that is only known when it runs.".into(),
                        };
                    }
                }
            }
            continue;
        }
        if prog == "xargs" && argv.iter().skip(1).filter_map(Arg::lit).any(|a| a == "git" || MAIL_PROGRAMS.contains(&a)) {
            return Resolution::Unresolvable {
                kind: ActionKind::EmailSend,
                reason: "xargs builds the command from its input, which the hook cannot read. Write the command out.".into(),
            };
        }
        let r = match prog.as_str() {
            "git" => resolve_git(argv, &dir),
            p if MAIL_PROGRAMS.contains(&p) => resolve_mail_cli(argv, &c.stdin, &dir),
            "osascript" => resolve_osascript(argv, &dir),
            _ => Resolution::NotInScope,
        };
        match r {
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
            // them (the hash binds every one).
            let kind = found[0].kind;
            let mut out = Resolved { kind, destinations: Vec::new(), payload: Vec::new(), site: None, fields_hash: None, notes: Vec::new() };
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

/// Read-only git, with no external program from the repository's config
/// (`core.fsmonitor`, pagers).
fn git_out(dir: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.fsmonitor=", "--no-pager"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn resolve_git(argv: &[Arg], dir: &Path) -> Resolution {
    let unresolvable = |why: &str| Resolution::Unresolvable { kind: ActionKind::GitPush, reason: why.to_string() };
    // Global options before the subcommand.
    let mut i = 1;
    let mut repo = dir.to_path_buf();
    let mut config_aliases: Vec<String> = Vec::new();
    while let Some(a) = argv.get(i) {
        let Some(s) = a.lit() else {
            return if argv.iter().any(|a| a.raw().contains("push")) {
                unresolvable("a git option is only known when the command runs. Write the push as a plain command.")
            } else {
                Resolution::NotInScope
            };
        };
        if !s.starts_with('-') {
            break;
        }
        match s {
            "-C" => {
                match argv.get(i + 1).and_then(Arg::lit) {
                    Some(p) => repo = join(&repo, p),
                    None => return unresolvable("`git -C` names a folder that is only known when it runs."),
                }
                i += 2;
            }
            "-c" => {
                if let Some(v) = argv.get(i + 1).and_then(Arg::lit) {
                    if v.to_ascii_lowercase().starts_with("alias.") {
                        config_aliases.push(v.to_string());
                    }
                }
                i += 2;
            }
            "--git-dir" | "--work-tree" | "--namespace" | "--exec-path" | "--config-env" => i += 2,
            _ => i += 1,
        }
    }
    let Some(sub) = argv.get(i).and_then(Arg::lit) else { return Resolution::NotInScope };
    let is_push = if sub == "push" {
        true
    } else {
        // An alias that runs push: from `-c alias.x=…` or the config.
        let from_flag = config_aliases.iter().find_map(|a| {
            let (k, v) = a.split_once('=')?;
            (k.eq_ignore_ascii_case(&format!("alias.{sub}"))).then(|| v.to_string())
        });
        let alias = from_flag.or_else(|| git_out(&repo, &["config", "--get", &format!("alias.{sub}")]));
        match alias {
            Some(v) if v.split_whitespace().any(|w| w == "push") || (v.starts_with('!') && v.contains("push")) => {
                if v.starts_with('!') {
                    return unresolvable(&format!("`git {sub}` is a shell alias that pushes; run `git push` itself."));
                }
                true
            }
            _ => false,
        }
    };
    if !is_push {
        return Resolution::NotInScope;
    }
    let Some(args) = all_literal(&argv[i + 1..]) else {
        return unresolvable("the push names a remote or a ref that is only known when it runs. Write them out.");
    };
    let mut positional = Vec::new();
    let mut flags = Vec::new();
    let mut j = 0;
    while j < args.len() {
        let a = &args[j];
        if a == "--" {
            positional.extend(args[j + 1..].iter().cloned());
            break;
        }
        if a.starts_with('-') {
            flags.push(a.clone());
            if matches!(a.as_str(), "-o" | "--push-option" | "--repo" | "--receive-pack" | "--exec") {
                if let Some(v) = args.get(j + 1) {
                    flags.push(v.clone());
                    j += 1;
                }
            }
        } else {
            positional.push(a.clone());
        }
        j += 1;
    }
    let Some(head) = git_out(&repo, &["rev-parse", "--verify", "HEAD^{commit}"]) else {
        return unresolvable("the hook cannot read the repository this push runs in (no commit at HEAD).");
    };
    let mut payload = vec![PayloadPart { label: "HEAD".into(), sha256: head.clone(), bytes: 0 }];
    let mut dest = Vec::new();
    let remote = positional.first().cloned();
    match &remote {
        Some(r) => {
            dest.push(format!("remote {r}"));
            if let Some(url) = git_out(&repo, &["remote", "get-url", "--push", r]) {
                dest.push(format!("url {url}"));
            }
        }
        None => {
            let upstream = git_out(&repo, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{push}"]);
            dest.push(format!("default push target {}", upstream.unwrap_or_else(|| "(none configured)".into())));
            if let Some(branch) = git_out(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]) {
                dest.push(format!("branch {branch}"));
            }
        }
    }
    for spec in positional.iter().skip(1) {
        dest.push(format!("ref {spec}"));
        let src = spec.trim_start_matches('+').split(':').next().unwrap_or("");
        if src.is_empty() {
            continue; // a delete of the remote ref: the spec itself is the payload
        }
        match git_out(&repo, &["rev-parse", "--verify", &format!("{src}^{{commit}}")]) {
            Some(c) => payload.push(PayloadPart { label: format!("ref {src}"), sha256: c, bytes: 0 }),
            None => {
                // A tag or a pattern: the object it names, or the refs list.
                match git_out(&repo, &["rev-parse", "--verify", src]) {
                    Some(c) => payload.push(PayloadPart { label: format!("ref {src}"), sha256: c, bytes: 0 }),
                    None => return unresolvable(&format!("the push names {src:?}, which the hook cannot resolve to an object.")),
                }
            }
        }
    }
    if flags.iter().any(|f| matches!(f.as_str(), "--all" | "--mirror" | "--tags" | "--follow-tags" | "--branches")) {
        let refs = git_out(&repo, &["for-each-ref", "--format=%(refname) %(objectname)"]).unwrap_or_default();
        payload.push(PayloadPart::of("all refs", refs.as_bytes()));
    }
    Resolution::Action(Resolved { kind: ActionKind::GitPush, destinations: dest, payload, site: None, fields_hash: None, notes: Vec::new() })
}

fn read_file(dir: &Path, p: &str) -> Option<Vec<u8>> {
    let path = join(dir, p);
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 64 * 1024 * 1024 {
        return None;
    }
    std::fs::read(&path).ok()
}

fn resolve_mail_cli(argv: &[Arg], stdin: &Stdin, dir: &Path) -> Resolution {
    let unresolvable = |why: String| Resolution::Unresolvable { kind: ActionKind::EmailSend, reason: why };
    let Some(args) = all_literal(argv) else {
        return unresolvable(
            "a recipient, the subject or an attachment of this send is only known when it runs. Write the recipients \
             as arguments and put the message in a file named in the command (`< message.txt`)."
                .into(),
        );
    };
    let mut payload = Vec::new();
    let mut dest: Vec<String> = Vec::new();
    let mut message: Option<Vec<u8>> = None;
    match stdin {
        Stdin::Inherit => {}
        Stdin::Text(t) => message = Some(t.as_bytes().to_vec()),
        Stdin::File(p) => match read_file(dir, p) {
            Some(b) => {
                payload.push(PayloadPart::of(format!("stdin {p}"), &b));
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
    if let (Some(m), Stdin::Text(_)) = (&message, stdin) {
        payload.push(PayloadPart::of("stdin text", m));
    }
    for a in args.iter().skip(1) {
        let v = a.strip_prefix('@').unwrap_or(a);
        if let Some(b) = read_file(dir, v) {
            payload.push(PayloadPart::of(format!("file {v}"), &b));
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
    Resolution::Action(Resolved { kind: ActionKind::EmailSend, destinations: dest, payload, site: None, fields_hash: None, notes: Vec::new() })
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

fn resolve_osascript(argv: &[Arg], dir: &Path) -> Resolution {
    let Some(args) = all_literal(argv) else {
        return Resolution::Unresolvable {
            kind: ActionKind::EmailSend,
            reason: "the script is only known when it runs; put it in a file named in the command.".into(),
        };
    };
    let mut script = String::new();
    let mut payload = Vec::new();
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
                        payload.push(PayloadPart::of(format!("script {}", args[i]), &b));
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
    Resolution::Action(Resolved { kind: ActionKind::EmailSend, destinations: dest, payload, site: None, fields_hash: None, notes: Vec::new() })
}

#[cfg(test)]
mod tests;
