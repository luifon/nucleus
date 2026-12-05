//! Limit readings and skill-use records for tool-free Claude Code sessions.

use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

/// The generations folder below the root (ADR-043's default `[generations]
/// dir`).
pub const GENERATIONS_DIR: &str = "generations";

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The canonical path of the running executable.
pub fn program() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    std::fs::canonicalize(&exe).ok().filter(|p| p.is_absolute())
}

/// The root of the instance this process belongs to; `fallback` (the
/// session's state root or folder) before the start gate ran.
pub fn instance_root(fallback: &Path) -> PathBuf {
    crate::instance::current().and_then(|c| c.root.clone()).unwrap_or_else(|| fallback.to_path_buf())
}

/// The status line command.
pub fn status_line_command(program: &Path, root: &Path) -> String {
    format!(
        "cd {} && {} usage limit-reading --workspace {}",
        quote(&root.to_string_lossy()),
        quote(&program.to_string_lossy()),
        quote(&root.to_string_lossy())
    )
}

/// The skill-use hook command (the binary itself, no script).
pub fn skill_hook_command(program: &Path, root: &Path) -> String {
    format!(
        "cd {} && {} skills record-use --workspace {}",
        quote(&root.to_string_lossy()),
        quote(&program.to_string_lossy()),
        quote(&root.to_string_lossy())
    )
}

/// The file-tool deny rules for the program's folder and the generations
/// folder (`//` = an absolute path in Claude Code's permission rules).
pub fn deny_rules(program: &Path, root: &Path) -> Vec<String> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(d) = program.parent() {
        dirs.push(d.to_path_buf());
    }
    dirs.push(root.join(GENERATIONS_DIR));
    let mut out = Vec::new();
    for d in dirs {
        let d = d.to_string_lossy().trim_start_matches('/').to_string();
        for tool in ["Edit", "Write", "MultiEdit", "NotebookEdit"] {
            out.push(format!("{tool}(//{d}/**)"));
        }
    }
    out
}

fn operator_status_line_extras(claude_dir: &Path) -> Map<String, Value> {
    let mut out = Map::new();
    let Ok(text) = std::fs::read_to_string(claude_dir.join("settings.json")) else { return out };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return out };
    for k in ["padding", "refreshInterval"] {
        if let Some(n) = v.pointer(&format!("/statusLine/{k}")).filter(|n| n.is_u64()) {
            out.insert(k.into(), n.clone());
        }
    }
    out
}

/// What one session gets.

pub struct Session<'a> {
    pub program: Option<&'a Path>,
    pub root: &'a Path,
    pub no_tools: bool,
    pub claude_dir: Option<&'a Path>,
}

pub fn build(session: Session<'_>) -> Option<String> {
    let program = session.program.filter(|path| path.is_absolute())?;
    if !session.no_tools || !session.root.is_absolute() {
        return None;
    }
    let mut line = Map::new();
    line.insert("type".into(), json!("command"));
    line.insert("command".into(), json!(status_line_command(program, session.root)));
    if let Some(dir) = session.claude_dir {
        line.extend(operator_status_line_extras(dir));
    }
    Some(json!({
        "statusLine": line,
        "hooks": { "PostToolUse": [{ "matcher": "Skill", "hooks": [{
            "type": "command",
            "command": skill_hook_command(program, session.root),
        }] }] },
        "permissions": { "deny": deny_rules(program, session.root) },
    }).to_string())
}
