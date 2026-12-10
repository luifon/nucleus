//! The `--settings` value of a tool-free Claude Code session that Nucleus
//! starts (ADR-049 C4): the file-tool deny rules of the program's folder
//! (`permissions.deny`), so the session cannot change the program. The
//! status line that ran `nucleus usage limit-reading` was removed with the
//! usage accounting (ADR-052, fourteenth round, second part).

use serde_json::json;
use std::path::{Path, PathBuf};

/// The canonical path of the running executable.
pub fn program() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    std::fs::canonicalize(&exe).ok().filter(|p| p.is_absolute())
}

/// The root of the instance this process belongs to; `fallback` (the
/// session's state root or folder) before the start gate ran.
pub fn instance_root(fallback: &Path) -> PathBuf {
    crate::instance::command_root().unwrap_or(fallback).to_path_buf()
}

/// The file-tool deny rules for the program's folder (`//` = an absolute
/// path in Claude Code's permission rules).
pub fn deny_rules(program: &Path, _root: &Path) -> Vec<String> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(d) = program.parent() {
        dirs.push(d.to_path_buf());
    }
    let mut out = Vec::new();
    for d in dirs {
        let d = d.to_string_lossy().trim_start_matches('/').to_string();
        for tool in ["Edit", "Write", "MultiEdit", "NotebookEdit"] {
            out.push(format!("{tool}(//{d}/**)"));
        }
    }
    out
}

/// What one session gets.

pub struct Session<'a> {
    pub program: Option<&'a Path>,
    pub root: &'a Path,
    pub no_tools: bool,
}

pub fn build(session: Session<'_>) -> Option<String> {
    let program = session.program.filter(|path| path.is_absolute())?;
    if !session.no_tools || !session.root.is_absolute() {
        return None;
    }
    Some(json!({
        "permissions": { "deny": deny_rules(program, session.root) },
    }).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// The deny rules of a no-tools session for a program in a test folder,
    /// as built before and after the status line was removed (ADR-052,
    /// fourteenth round, second part).
    fn expected_deny(bin: &Path) -> Value {
        let d = bin.to_string_lossy().trim_start_matches('/').to_string();
        json!([
            format!("Edit(//{d}/**)"),
            format!("Write(//{d}/**)"),
            format!("MultiEdit(//{d}/**)"),
            format!("NotebookEdit(//{d}/**)"),
        ])
    }

    #[test]
    fn a_no_tools_session_gets_the_deny_rules_of_the_program_folder() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        let built = build(Session { program: Some(&bin.join("nucleus")), root: &t.path().join("ws"), no_tools: true }).unwrap();
        eprintln!("{built}");
        let v: Value = serde_json::from_str(&built).unwrap();
        assert_eq!(v["permissions"]["deny"], expected_deny(&bin), "{built}");
        // No status line, and nothing besides the deny rules.
        assert!(v.get("statusLine").is_none(), "{built}");
        assert!(!built.contains("usage"), "{built}");
        assert_eq!(v, json!({ "permissions": { "deny": expected_deny(&bin) } }), "{built}");
    }

    /// A session with tools, or without an absolute program or root, gets
    /// no `--settings` value from here.
    #[test]
    fn only_a_no_tools_session_with_absolute_paths_gets_settings() {
        let t = tempfile::tempdir().unwrap();
        let program = t.path().join("bin/nucleus");
        let root = t.path().join("ws");
        assert!(build(Session { program: Some(&program), root: &root, no_tools: false }).is_none());
        assert!(build(Session { program: None, root: &root, no_tools: true }).is_none());
        assert!(build(Session { program: Some(Path::new("bin/nucleus")), root: &root, no_tools: true }).is_none());
        assert!(build(Session { program: Some(&program), root: Path::new("ws"), no_tools: true }).is_none());
    }
}
