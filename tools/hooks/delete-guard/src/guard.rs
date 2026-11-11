//! The decision for one Bash command (ADR-041 §1.3–§1.6).
//!
//! 1. Parse the command (bash grammar). A parse failure is refused.
//! 2. Find every delete action. A part the guard cannot read is refused with
//!    a request to rewrite it.
//! 3. No delete action, or an empty list: the command passes untouched.
//! 4. Run the dry run of each action and build one sorted list.
//! 5. A list that needs the operator goes to ADR-040 (`approval`), which
//!    grants nothing yet: refused.
//! 6. Otherwise the first attempt is refused with the list and a token; an
//!    attempt that carries the token passes only when the token computed
//!    again from the same command, folder and list is equal.

use crate::approval::{self, ApprovalRequest, OperatorDecision};
use crate::dryrun;
use crate::policy::{Case, Policy};
use crate::runner::Runner;
use crate::walk::{self, Env};
use sha2::{Digest, Sha256};
use std::path::Path;

/// The comment that carries the token on the second attempt.
pub const MARKER: &str = "# delete-guard:";
const TOKEN_LEN: usize = 16;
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
    pub session_id: Option<&'a str>,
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

pub fn token(cwd: &Path, command: &str, manifest_hash: &str) -> String {
    sha256_hex(&[
        "delete-guard token v1",
        &cwd.to_string_lossy(),
        command,
        manifest_hash,
    ])[..TOKEN_LEN]
        .to_string()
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

pub fn decide(input: &Input, policy: &Policy, runner: &dyn Runner) -> Decision {
    let (command, given) = split_marker(input.command);
    let env = Env {
        home: input.home.to_path_buf(),
        cwd: input.cwd.to_path_buf(),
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
            "Delete guard (ADR-041): the guard cannot read part of this command, so it cannot list what it deletes. The command has not run.\n{}\nRewrite the command in a plain form: literal paths (globs are fine), no variables or command substitutions in what it deletes, no eval of non-literal text, no inline code that deletes or starts programs.\n{}",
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
        let l = dryrun::list(op, runner);
        items.extend(l.items);
        unlisted.extend(l.unlisted);
    }
    items.sort();
    items.dedup_by(|a, b| a.line == b.line);
    if items.is_empty() && unlisted.is_empty() {
        return Decision::Pass;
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
        return match approval::operator_approval(&req) {
            OperatorDecision::Granted => Decision::Pass,
            OperatorDecision::NotGranted(why) => {
                Decision::Deny(escalated_text(&why, &cases, &lines, input.home))
            }
        };
    }
    let expected = token(input.cwd, command, &mhash);
    match given {
        Some(t) if t == expected => Decision::Pass,
        Some(_) => Decision::Deny(list_text(
            "the list of what this command deletes is not the one the token was given for (the files or the command changed). The command has not run. This is the list now",
            &lines,
            &expected,
            input.home,
        )),
        None => Decision::Deny(list_text(
            &format!("this command deletes or overwrites the {} item(s) below. The command has not run", lines.len()),
            &lines,
            &expected,
            input.home,
        )),
    }
}

fn list_text(head: &str, lines: &[String], token: &str, home: &Path) -> String {
    format!(
        "Delete guard (ADR-041): {head}:\n{}\n\nCheck the list. To run the command, send it again unchanged with this comment at its end:\n  {MARKER} {token}\nThe guard lists the items again and lets the command run only if the list is the same.\nIf an item must not be deleted, change the command. {}",
        lines.iter().map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n"),
        trash_hint(home)
    )
}

fn escalated_text(why: &str, cases: &[Case], lines: &[String], home: &Path) -> String {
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
        "Delete guard (ADR-041): this delete goes to the operator: {why}. The guard refuses it, with or without a token. The command has not run.\nReasons:\n{}\nList ({} item(s)):\n{}{more}\nAsk the operator, or change the command so that it deletes at most 20 items inside the working folder or /tmp. {}",
        cases.iter().map(|c| format!("  - {}", c.describe())).collect::<Vec<_>>().join("\n"),
        lines.len(),
        shown.join("\n"),
        trash_hint(home)
    )
}
