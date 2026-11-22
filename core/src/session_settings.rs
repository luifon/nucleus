//! The `--settings` value of every Claude Code session Nucleus starts
//! (ADR-049 C4, ruling D4.1; C8's skill-use hook; the C4 fix round).
//!
//! The value is the session's write sandbox (ADR-041 layer 2,
//! `sandbox::SandboxSpec`) and, when the session cannot change the program
//! they run ([`protected`]), three more keys:
//!
//! - `statusLine`: `<program> usage limit-reading --workspace <root>`, which
//!   records the subscription's limit reading and prints the operator's own
//!   status line (`usage::limits`); `padding` and `refreshInterval` are
//!   copied from his own `statusLine` when he has them. `--settings` is the
//!   command-line level of Claude Code's settings, above user and project
//!   files (<https://code.claude.com/docs/en/settings>, "Settings
//!   precedence"), so this command replaces his for these sessions; it runs
//!   his own command itself.
//! - `hooks.PostToolUse` on `Skill`: `<program> skills record-use
//!   --workspace <root>` with the hook payload on stdin. No script: the
//!   workspace's `tools/stamp-skill-last-used.py` stays only the operator's
//!   own project entry. Hook entries merge across settings levels
//!   (<https://code.claude.com/docs/en/hooks>), so a session whose project
//!   is this workspace also runs that project entry, which does nothing when
//!   `NUCLEUS_SESSION` is set; the store's unique index is the second guard.
//! - `permissions.deny`: the file tools (`Edit`, `Write`, `MultiEdit`,
//!   `NotebookEdit`) on the program's folder and the instance's generations
//!   folder, so the session cannot replace the program with them. The
//!   sandbox covers shell commands only
//!   (<https://code.claude.com/docs/en/sandboxing>, "What runs outside the
//!   sandbox"); deny rules bind the file tools.
//!
//! **The program** ([`program`]) is the canonical path of the running
//! executable, the binary that starts the session: on the control machine
//! the workspace's installed binary (ADR-043 renames each generation's copy
//! to `target/release/nucleus`), on a node the node's root-owned binary. It
//! is never built from a session's folder, a clone, a profile checkout or
//! the registry. **The root** is the instance this process belongs to (the
//! root the start gate resolved, `instance::current`), else the session's
//! state root (the same root the task worker gives its sessions).
//!
//! **When the keys are left out:** the program and the hook command run
//! outside the sandbox in every update, so a session that could replace the
//! program file must not get them. [`protected`] holds when the session has
//! no tools at all, or its sandbox is on and the program's path is in its
//! `denyWrite` list or outside both its `allowWrite` list and its working
//! folder. A session for which it does not hold (every bot session while
//! `[sandbox] enabled = false`, the template's value) gets the sandbox
//! settings alone: no reading and no skill record from those sessions.
//!
//! The TypeScript bot gets the same value from this module through `nucleus
//! sandbox settings --session` (the binary it starts, so the program is
//! that binary): one implementation.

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

/// Fail closed if the installed executable cannot run the connector gate.
fn connector_hook_command(program: &Path, root: &Path) -> String {
    format!("cd {} && {} approvals connector-gate || exit 2",
        quote(&root.to_string_lossy()), quote(&program.to_string_lossy()))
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

fn under(path: &Path, dir: &Path) -> bool {
    path.starts_with(dir)
}

fn paths(v: &Value, key: &str) -> Vec<PathBuf> {
    v.pointer(&format!("/sandbox/filesystem/{key}"))
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).map(PathBuf::from).collect())
        .unwrap_or_default()
}

/// Whether a session with this sandbox value, working folder and tools
/// cannot write `program` with a shell command (see the module text).
pub fn protected(sandbox: Option<&Value>, program: &Path, cwd: &Path, no_tools: bool) -> bool {
    if no_tools {
        return true;
    }
    let Some(v) = sandbox else { return false };
    if v.pointer("/sandbox/enabled").and_then(|e| e.as_bool()) != Some(true) {
        return false;
    }
    if paths(v, "denyWrite").iter().any(|d| under(program, d)) {
        return true;
    }
    !(under(program, cwd) || paths(v, "allowWrite").iter().any(|a| under(program, a)))
}

/// `padding` and `refreshInterval` of the operator's own `statusLine`
/// (read only) in `claude_dir/settings.json`.
pub fn operator_status_line_extras(claude_dir: &Path) -> Map<String, Value> {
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
#[derive(Debug, Clone, PartialEq)]
pub struct Built {
    /// The `--settings` value; `None` when there is nothing to pass.
    pub settings: Option<String>,
    /// The status line and the hook were added.
    pub added: bool,
}

/// The inputs of one session's settings.
pub struct Session<'a> {
    pub sandbox: Option<Value>,
    pub program: Option<&'a Path>,
    pub root: &'a Path,
    pub cwd: &'a Path,
    pub no_tools: bool,
    /// The session's Claude configuration folder (for his status line's
    /// extras); `None`: none copied.
    pub claude_dir: Option<&'a Path>,
}

/// Build one session's `--settings` value.
pub fn build(s: Session<'_>) -> Built {
    let add = s.root.is_absolute() && s.program.is_some_and(|p| p.is_absolute() && protected(s.sandbox.as_ref(), p, s.cwd, s.no_tools));
    let mut obj = match s.sandbox {
        Some(Value::Object(m)) => m,
        Some(other) => return Built { settings: Some(other.to_string()), added: false },
        None if !add => return Built { settings: None, added: false },
        None => Map::new(),
    };
    if add {
        let program = s.program.expect("checked");
        let mut line = Map::new();
        line.insert("type".into(), json!("command"));
        line.insert("command".into(), json!(status_line_command(program, s.root)));
        if let Some(d) = s.claude_dir {
            line.extend(operator_status_line_extras(d));
        }
        obj.insert("statusLine".into(), Value::Object(line));
        let mut hooks = json!({ "PostToolUse": [{ "matcher": "Skill", "hooks": [{ "type": "command", "command": skill_hook_command(program, s.root) }] }] });
        if obj.get("sandbox").and_then(|sb| sb.pointer("/network/strictAllowlist")).and_then(Value::as_bool) == Some(true) {
            hooks["SessionStart"] = json!([{ "matcher": "startup", "hooks": [{
                "type": "command",
                "command": format!("cd {} && {} engineers context --hook", quote(&s.root.to_string_lossy()), quote(&program.to_string_lossy()))
            }]}]);
        }
        if obj.get("sandbox").and_then(|sb| sb.pointer("/network/strictAllowlist")).and_then(Value::as_bool) == Some(true) && !s.no_tools {
            hooks["PreToolUse"] = json!([{ "matcher": "*", "hooks": [{
                "type": "command", "command": connector_hook_command(program, s.root), "timeout": 30, "onFailure": "block"
            }]}]);
        }
        obj.insert("hooks".into(), hooks);
        let mut deny = deny_rules(program, s.root);
        if let Some(added) = obj.get("permissions").and_then(|permissions| permissions["deny"].as_array()) {
            deny.extend(added.iter().filter_map(Value::as_str).map(str::to_owned));
        }
        obj.insert("permissions".into(), json!({ "deny": deny }));
    }
    Built { settings: Some(Value::Object(obj).to_string()), added: add }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox(enabled: bool, allow: &[&str], deny: &[&str]) -> Value {
        json!({ "sandbox": { "enabled": enabled, "filesystem": { "allowWrite": allow, "denyWrite": deny } } })
    }

    #[test]
    fn the_program_must_be_out_of_the_sessions_reach() {
        let prog = Path::new("/srv/acme/nucleus/target/release/nucleus");
        let ws = Path::new("/srv/acme/nucleus");
        let clone = Path::new("/srv/clones/acme__widget/run-1-item-1");
        // Sandbox off: a shell command can write anything.
        assert!(!protected(Some(&sandbox(false, &[], &[])), prog, clone, false));
        assert!(!protected(None, prog, clone, false));
        // In the working folder, or an allowed folder, and not denied.
        assert!(!protected(Some(&sandbox(true, &[], &[])), prog, ws, false));
        assert!(!protected(Some(&sandbox(true, &["/srv/acme/nucleus/target"], &[])), prog, clone, false));
        // Denied (the agentic profile denies the root entries), or outside
        // every writable folder.
        assert!(protected(Some(&sandbox(true, &["/srv/acme/nucleus/memory"], &["/srv/acme/nucleus/target"])), prog, ws, false));
        assert!(protected(Some(&sandbox(true, &[], &[])), prog, clone, false));
        // No tools: nothing can write.
        assert!(protected(None, prog, ws, true));
    }

    #[test]
    fn keys_are_added_only_when_protected_and_name_the_program_and_root() {
        let prog = Path::new("/opt/acme/nucleus");
        let root = Path::new("/srv/acme/nucleus");
        let b = build(Session { sandbox: Some(sandbox(false, &[], &[])), program: Some(prog), root, cwd: root, no_tools: false, claude_dir: None });
        assert_eq!(b, Built { settings: Some(sandbox(false, &[], &[]).to_string()), added: false });
        let b = build(Session { sandbox: Some(sandbox(true, &[], &[])), program: Some(prog), root, cwd: root, no_tools: false, claude_dir: None });
        assert!(b.added);
        let v: Value = serde_json::from_str(&b.settings.unwrap()).unwrap();
        assert_eq!(v["statusLine"]["command"], "cd '/srv/acme/nucleus' && '/opt/acme/nucleus' usage limit-reading --workspace '/srv/acme/nucleus'");
        assert_eq!(
            v["hooks"]["PostToolUse"][0]["hooks"][0]["command"],
            "cd '/srv/acme/nucleus' && '/opt/acme/nucleus' skills record-use --workspace '/srv/acme/nucleus'"
        );
        let deny: Vec<&str> = v["permissions"]["deny"].as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
        assert!(deny.contains(&"Write(//opt/acme/**)") && deny.contains(&"Edit(//srv/acme/nucleus/generations/**)"), "{deny:?}");
        assert!(!v.to_string().contains("stamp-skill"), "no script");
        // A relative root, or no program: nothing added.
        assert!(!build(Session { sandbox: None, program: Some(prog), root: Path::new("."), cwd: root, no_tools: true, claude_dir: None }).added);
        assert!(!build(Session { sandbox: None, program: None, root, cwd: root, no_tools: true, claude_dir: None }).added);
    }

    #[test]
    fn swarm_settings_install_the_fail_closed_gate_and_start_evidence_hook() {
        let program = Path::new("/opt/acme/nucleus");
        let root = Path::new("/srv/acme/nucleus");
        let mut config = sandbox(true, &[], &[]);
        config["sandbox"]["network"]["strictAllowlist"] = json!(true);
        let built = build(Session { sandbox: Some(config), program: Some(program), root, cwd: root, no_tools: false, claude_dir: None });
        let settings: Value = serde_json::from_str(&built.settings.unwrap()).unwrap();
        assert_eq!(settings["hooks"]["PreToolUse"], json!([{"matcher":"*","hooks":[{
            "type":"command",
            "command":"cd '/srv/acme/nucleus' && '/opt/acme/nucleus' approvals connector-gate || exit 2",
            "timeout":30,
            "onFailure":"block"
        }]}]));
        assert_eq!(settings["hooks"]["SessionStart"], json!([{"matcher":"startup","hooks":[{
            "type":"command",
            "command":"cd '/srv/acme/nucleus' && '/opt/acme/nucleus' engineers context --hook"
        }]}]));
    }

    #[test]
    fn his_padding_and_refresh_interval_are_copied() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("settings.json"), r#"{"statusLine":{"type":"command","command":"x","padding":2,"refreshInterval":5,"other":1}}"#).unwrap();
        let m = operator_status_line_extras(d.path());
        assert_eq!(Value::Object(m), json!({"padding": 2, "refreshInterval": 5}));
        assert!(operator_status_line_extras(&d.path().join("missing")).is_empty());
    }

    #[test]
    fn paths_are_quoted_for_the_shell() {
        assert_eq!(
            status_line_command(Path::new("/w/it's/nucleus"), Path::new("/w/it's")),
            r"cd '/w/it'\''s' && '/w/it'\''s/nucleus' usage limit-reading --workspace '/w/it'\''s'"
        );
    }
}
