//! The decision for one Bash command (ADR-041 §1.3–§1.6).
//!
//! 1. Parse the command (bash grammar). A parse failure is refused.
//! 2. Find every delete action. A part the guard cannot read is refused with
//!    a request to rewrite it.
//! 3. No delete action, or an empty list: the command passes untouched.
//! 4. List each action (the dry run) and build one sorted list.
//! 5. A list that needs the operator goes to ADR-040 (`approval`): it runs
//!    once the operator approved exactly this command, folder, session and
//!    list; otherwise it is refused, and the request waits for him.
//! 6. Otherwise the first attempt is refused with the list and a token. An
//!    attempt that carries a token passes only when the guard issued that
//!    token for the same session, folder, command and list, less than ten
//!    minutes ago, and it was not used before (`tokens.rs`).

use crate::approval::{self, ApprovalRequest, OperatorDecision};
use crate::deadline;
use crate::dryrun::{self, Ctx};
use crate::policy::{Case, Policy};
use crate::tokens::{self, Rejected, TOKEN_LEN};
use crate::walk::{self, Env};
use sha2::{Digest, Sha256};
use std::path::Path;

/// The comment that carries the token on the second attempt.
pub const MARKER: &str = "# delete-guard:";
/// Items shown in a refusal that goes to the operator.
const SHOWN_ESCALATED: usize = 20;

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// Let the command through to the normal permission flow.
    Pass,
    /// Refuse; the text goes back to the session.
    Deny(String),
}

pub struct Input<'a> {
    pub command: &'a str,
    pub cwd: &'a Path,
    pub home: &'a Path,
    /// The hook input's `session_id`; required for a token.
    pub session_id: Option<&'a str>,
    /// Where issued tokens are stored.
    pub state_dir: &'a Path,
}

fn sha256_hex(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0u8]);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn manifest_hash(lines: &[String]) -> String {
    sha256_hex(&["delete-guard manifest v1", &lines.join("\n")])
}

pub fn action_hash(cwd: &Path, command: &str, session_id: Option<&str>) -> String {
    sha256_hex(&[
        "delete-guard action v1",
        "Bash",
        &cwd.to_string_lossy(),
        session_id.unwrap_or(""),
        command,
    ])
}

/// Split the token comment off the end of a command. The comment counts only
/// when the parser reads the command with and without it the same way, so a
/// `# delete-guard:` inside a string or a heredoc is not a token.
pub fn split_marker(full: &str) -> (&str, Option<String>) {
    let trimmed = full.trim_end();
    let Some(at) = trimmed.rfind(MARKER) else {
        return (full, None);
    };
    let tok = trimmed[at + MARKER.len()..].trim();
    if tok.len() != TOKEN_LEN
        || !tok
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return (full, None);
    }
    let command = trimmed[..at].trim_end();
    let (Ok(a), Ok(b)) = (walk::parse(trimmed), walk::parse(command)) else {
        return (full, None);
    };
    if format!("{a:?}") != format!("{b:?}") {
        return (full, None);
    }
    (command, Some(tok.to_string()))
}

fn trash_hint(home: &Path) -> String {
    let trash = if cfg!(target_os = "macos") {
        home.join(".Trash")
    } else {
        home.join(".local/share/Trash/files")
    };
    format!(
        "To remove files without this check, move them to the Trash instead: mv <path> {}/",
        trash.display()
    )
}

/// The decision, within the time limit (finding H14).
pub fn decide(input: &Input, policy: &Policy) -> Decision {
    decide_with(input, policy, &Ctx::system(input.home))
}

pub fn decide_with(input: &Input, policy: &Policy, ctx: &Ctx) -> Decision {
    deadline::start(deadline::DECIDE_LIMIT);
    let d = decide_inner(input, policy, ctx);
    if deadline::check().is_err() {
        if let Decision::Pass = d {
            return Decision::Deny(format!(
                "Delete guard (ADR-041): the guard did not finish within {}s, so it refuses the command. The command has not run. Split it into smaller commands. {}",
                deadline::DECIDE_LIMIT.as_secs(),
                trash_hint(input.home)
            ));
        }
    }
    d
}

fn decide_inner(input: &Input, policy: &Policy, ctx: &Ctx) -> Decision {
    let (command, given) = split_marker(input.command);
    let env = Env {
        home: input.home.to_path_buf(),
        cwd: input.cwd.to_path_buf(),
        guarded: crate::guarded::Guarded::for_user(input.home, input.state_dir),
    };
    let found = match walk::analyze(command, &env) {
        Ok(f) => f,
        Err(e) => {
            return Decision::Deny(format!(
                "Delete guard (ADR-041): the guard cannot parse this command with the bash grammar ({e}), so it cannot tell whether it deletes anything. The command has not run.\nRewrite it in plain bash syntax.\n{}",
                trash_hint(input.home)
            ))
        }
    };
    if !found.refusals.is_empty() {
        return Decision::Deny(format!(
            "Delete guard (ADR-041): the guard cannot read part of this command, so it cannot list what it deletes. The command has not run.\n{}\nRewrite the command in a plain form: literal paths (globs are fine), no variables or command substitutions in what it deletes, no eval of non-literal text, no inline code that deletes or starts programs, and each delete as a command of its own.\n{}",
            found.refusals.iter().map(|r| format!("  - {r}")).collect::<Vec<_>>().join("\n"),
            trash_hint(input.home)
        ));
    }
    if found.ops.is_empty() {
        return Decision::Pass;
    }
    let mut items = Vec::new();
    let mut unlisted = Vec::new();
    for op in &found.ops {
        let l = dryrun::list(op, ctx);
        items.extend(l.items);
        unlisted.extend(l.unlisted);
    }
    if let Err(e) = deadline::check() {
        unlisted.push(e);
    }
    items.sort();
    items.dedup_by(|a, b| a.line == b.line);
    if items.is_empty() && unlisted.is_empty() {
        return Decision::Pass;
    }
    if policy.large_only && !unlisted.is_empty() {
        return Decision::Deny(format!("Delete guard could not count this deletion: {}. Rewrite it as a command whose targets can be listed.", unlisted.join("; ")));
    }
    let lines: Vec<String> = items.iter().map(|i| i.line.clone()).collect();
    let mhash = manifest_hash(&lines);
    let cases = policy.cases(&items, &unlisted);
    if !cases.is_empty() {
        let req = ApprovalRequest {
            session_id: input.session_id,
            cwd: input.cwd,
            command,
            action_hash: action_hash(input.cwd, command, input.session_id),
            manifest: &lines,
            manifest_hash: mhash.clone(),
            cases: &cases,
        };
        return match approval::operator_approval(&req, &policy.approvals) {
            OperatorDecision::Granted => Decision::Pass,
            OperatorDecision::Pending(message) => {
                Decision::Deny(pending_text(&message, &cases, &lines))
            }
            OperatorDecision::NotGranted(why) => {
                Decision::Deny(escalated_text(&why, &cases, &lines, input.home))
            }
        };
    }
    if policy.large_only {
        return Decision::Pass;
    }
    let Some(session) = input.session_id.filter(|s| !s.is_empty()) else {
        return Decision::Deny(format!(
            "Delete guard (ADR-041): this command deletes {} item(s), and the hook input has no session id, so the guard cannot issue a token. The command has not run.",
            lines.len()
        ));
    };
    // A single rm with globs: the token goes only to the same command with
    // each path written out, so files that match later are not deleted
    // unlisted (finding M3).
    if let Some(g) = &found.glob_rewrite {
        let b = tokens::binding(session, input.cwd, &g.command, &mhash);
        let head = if given.is_some() {
            "this command uses globs, so a token is accepted only on the command with the paths written out. The command has not run".to_string()
        } else {
            format!("this command deletes or overwrites the {} item(s) below. The command has not run", lines.len())
        };
        return issue_and_deny(input, &b, &lines, Some(g.command.clone()), &head);
    }
    let binding = tokens::binding(session, input.cwd, command, &mhash);
    match given {
        Some(t) => match tokens::consume(input.state_dir, &t, &binding) {
            Ok(Ok(())) => Decision::Pass,
            Ok(Err(Rejected::Mismatch)) => issue_and_deny(
                input,
                &binding,
                &lines,
                None,
                "the list of what this command deletes is not the one the token was given for (the session, the folder, the files or the command changed). The command has not run. This is the list now",
            ),
            Ok(Err(Rejected::Unknown)) => issue_and_deny(
                input,
                &binding,
                &lines,
                None,
                "the token was not issued by the guard for this command, was used already, or is older than 10 minutes. The command has not run. This is the list now",
            ),
            Err(e) => Decision::Deny(format!(
                "Delete guard (ADR-041): the token store cannot be used ({e}). The command has not run."
            )),
        },
        None => issue_and_deny(
            input,
            &binding,
            &lines,
            None,
            &format!("this command deletes or overwrites the {} item(s) below. The command has not run", lines.len()),
        ),
    }
}

fn issue_and_deny(input: &Input, binding: &str, lines: &[String], send: Option<String>, head: &str) -> Decision {
    match tokens::issue(input.state_dir, binding) {
        Ok(token) => Decision::Deny(list_text(head, lines, &token, send.as_deref(), input.home)),
        Err(e) => Decision::Deny(format!(
            "Delete guard (ADR-041): the token store cannot be used ({e}). The command has not run."
        )),
    }
}

fn list_text(head: &str, lines: &[String], token: &str, send: Option<&str>, home: &Path) -> String {
    let how = match send {
        Some(cmd) => format!(
            "To run it, send this command (the globs written out as paths), with the comment at its end:\n  {cmd} {MARKER} {token}"
        ),
        None => format!(
            "To run the command, send it again unchanged with this comment at its end:\n  {MARKER} {token}"
        ),
    };
    format!(
        "Delete guard (ADR-041): {head}:\n{}\n\nCheck the list. {how}\nThe token works once, for this session, within 10 minutes. The guard lists the items again and lets the command run only if the list is the same.\nIf an item must not be deleted, change the command. {}",
        lines.iter().map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n"),
        trash_hint(home)
    )
}

/// The list of an escalated delete.
fn escalated_list(cases: &[Case], lines: &[String]) -> String {
    let shown: Vec<String> = lines
        .iter()
        .take(SHOWN_ESCALATED)
        .map(|l| format!("  {l}"))
        .collect();
    let more = if lines.len() > SHOWN_ESCALATED {
        format!("\n  … and {} more", lines.len() - SHOWN_ESCALATED)
    } else {
        String::new()
    };
    format!(
        "Reasons:\n{}\nList ({} item(s)):\n{}{more}",
        cases.iter().map(|c| format!("  - {}", c.describe())).collect::<Vec<_>>().join("\n"),
        lines.len(),
        shown.join("\n"),
    )
}

/// A delete recorded as an ADR-040 request: the approval program's message
/// comes last, so the session's turn ends with its "waiting for approval
/// #N" line.
fn pending_text(message: &str, cases: &[Case], lines: &[String]) -> String {
    format!(
        "Delete guard (ADR-041): this delete needs the operator's approval. The command has not run.\n{}\nAfter the approval, send exactly the same command once, without a token comment.\n{message}",
        escalated_list(cases, lines)
    )
}

fn escalated_text(why: &str, cases: &[Case], lines: &[String], home: &Path) -> String {
    format!(
        "Delete guard (ADR-041): this delete goes to the operator: {why}. The guard refuses it, with or without a token. The command has not run.\n{}\nAsk the operator, or change the command so that it deletes at most 20 items inside the working folder or /tmp. {}",
        escalated_list(cases, lines),
        trash_hint(home)
    )
}
