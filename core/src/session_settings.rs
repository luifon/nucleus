//! The `--settings` value of every Claude Code session Nucleus starts
//! (ADR-049 C4, ruling D4.1; C8's skill-use hook).
//!
//! The value is the session's write sandbox (ADR-041 layer 2,
//! `sandbox::SandboxSpec`) with two more keys:
//!
//! - `statusLine`: `nucleus usage limit-reading`, which records the
//!   subscription's limit reading and prints the operator's own status line
//!   (`usage::limits`). `--settings` is the command-line level of Claude
//!   Code's settings, above user and project files
//!   (<https://code.claude.com/docs/en/settings>, "Settings precedence"), so
//!   this command replaces the operator's for these sessions; it runs his
//!   own command itself.
//! - `hooks.PostToolUse`: the `Skill` hook of C8 with the workspace named
//!   (`--workspace`), so sessions outside the workspace's folder (pipeline
//!   clones, engineer sessions in other repositories, area agents) are
//!   recorded in this workspace's store. Hook entries merge across settings
//!   levels (<https://code.claude.com/docs/en/hooks>: "Hook entries merge
//!   across settings levels rather than replacing each other"), so a session
//!   whose project is this workspace also runs the project's own entry of
//!   the same hook: that entry does nothing in a Nucleus session (the
//!   script exits when `NUCLEUS_SESSION` is set and no `--workspace` is
//!   given), and the store's unique index (one row per skill, label,
//!   session and day) is the second guard.
//!
//! Both commands and hooks run outside the session's sandbox
//! (<https://code.claude.com/docs/en/sandboxing>, "What runs outside the
//! sandbox").
//!
//! The Rust and the TypeScript builder (`messaging/whatsapp/src/
//! session_settings.ts`) are checked against the same fixture,
//! `core/testdata/session_settings.json`.

use serde_json::{Map, Value, json};
use std::path::Path;

/// The binary the commands run, relative to the workspace.
pub const BINARY: &str = "target/release/nucleus";
/// The skill-use hook script, relative to the workspace.
pub const SKILL_HOOK: &str = "tools/stamp-skill-last-used.py";

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The status line command for the sessions of `workspace`.
pub fn status_line_command(workspace: &Path) -> String {
    let w = workspace.to_string_lossy();
    format!(
        "cd {} && {} usage limit-reading --workspace {}",
        quote(&w),
        quote(&workspace.join(BINARY).to_string_lossy()),
        quote(&w)
    )
}

/// The skill-use hook command for the sessions of `workspace`.
pub fn skill_hook_command(workspace: &Path) -> String {
    format!("python3 {} --workspace {}", quote(&workspace.join(SKILL_HOOK).to_string_lossy()), quote(&workspace.to_string_lossy()))
}

/// The keys Nucleus adds; `None` for a workspace path that is not absolute
/// (a command with a relative path would resolve against the session's own
/// folder).
pub fn nucleus_entries(workspace: &Path) -> Option<Map<String, Value>> {
    if !workspace.is_absolute() {
        return None;
    }
    let mut m = Map::new();
    m.insert("statusLine".into(), json!({ "type": "command", "command": status_line_command(workspace) }));
    m.insert(
        "hooks".into(),
        json!({ "PostToolUse": [{ "matcher": "Skill", "hooks": [{ "type": "command", "command": skill_hook_command(workspace) }] }] }),
    );
    Some(m)
}

/// The `--settings` value: `sandbox` (the sandbox's settings object, if
/// any) with the Nucleus keys added. `None` when there is nothing to pass.
pub fn settings_value(sandbox: Option<Value>, workspace: &Path) -> Option<String> {
    let entries = nucleus_entries(workspace);
    let mut obj = match sandbox {
        Some(Value::Object(m)) => m,
        Some(other) => return Some(other.to_string()),
        None if entries.is_none() => return None,
        None => Map::new(),
    };
    if let Some(e) = entries {
        obj.extend(e);
    }
    Some(Value::Object(obj).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Fixture {
        workspace: String,
        cases: Vec<Case>,
    }

    #[derive(serde::Deserialize)]
    struct Case {
        sandbox: Value,
        expected: Value,
    }

    /// The fixture shared with the TypeScript builder.
    #[test]
    fn the_settings_match_the_shared_fixture() {
        let f: Fixture = serde_json::from_str(include_str!("../testdata/session_settings.json")).unwrap();
        for c in f.cases {
            let got: Value = serde_json::from_str(&settings_value(Some(c.sandbox), Path::new(&f.workspace)).unwrap()).unwrap();
            assert_eq!(got, c.expected);
        }
    }

    #[test]
    fn a_relative_workspace_adds_nothing_and_no_sandbox_gives_only_the_nucleus_keys() {
        assert_eq!(settings_value(None, Path::new(".")), None);
        assert_eq!(settings_value(Some(json!({"sandbox": {"enabled": false}})), Path::new(".")).unwrap(), r#"{"sandbox":{"enabled":false}}"#);
        let only: Value = serde_json::from_str(&settings_value(None, Path::new("/w")).unwrap()).unwrap();
        assert_eq!(only.as_object().unwrap().keys().collect::<Vec<_>>(), vec!["hooks", "statusLine"]);
    }

    #[test]
    fn paths_are_quoted_for_the_shell() {
        assert_eq!(
            status_line_command(Path::new("/w/it's here")),
            r"cd '/w/it'\''s here' && '/w/it'\''s here/target/release/nucleus' usage limit-reading --workspace '/w/it'\''s here'"
        );
        assert_eq!(skill_hook_command(Path::new("/w")), "python3 '/w/tools/stamp-skill-last-used.py' --workspace '/w'");
    }
}
