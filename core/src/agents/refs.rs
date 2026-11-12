//! The paths and commands a knowledge file names, checked against a
//! checkout of the repository by code (ADR-042 §3.7, the size review).
//!
//! A reference is a code span (single backticks) or a line of a fenced
//! code block. A span with a space, or one that starts with a known
//! command, is a command; a span with a `/` or a file extension is a path.
//! Anything else is not checked.
//!
//! - A path is live when it exists under the checkout (`./` and a
//!   `:line` suffix are removed; for a glob, the directory before the first
//!   wildcard must exist). Absolute and `~/` paths are not checked.
//! - A command: `npm|pnpm|yarn run X` (and `yarn X`) needs script `X` in
//!   `package.json`; `make X` a `X:` rule in a Makefile; `just X` a
//!   justfile; `cargo …` a `Cargo.toml`; a relative program (`./x`,
//!   `tools/x.sh`) must exist; any other program must be on `PATH`.

use serde::Serialize;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum RefState {
    Live,
    Dead,
    /// Not checked (an absolute path, a word that is neither).
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct CheckedRef {
    pub text: String,
    /// `path` or `command`.
    pub kind: String,
    pub state: RefState,
    pub why: String,
}

const COMMANDS: &[&str] = &[
    "npm", "npx", "pnpm", "yarn", "make", "just", "cargo", "go", "python", "python3", "node", "bash", "sh", "git", "gh",
    "docker", "rustc", "pytest", "uv", "deno", "bun",
];

fn looks_like_path(s: &str) -> bool {
    if s.contains(char::is_whitespace) {
        return false;
    }
    let s = s.trim_start_matches("./");
    s.contains('/') || s.rsplit_once('.').is_some_and(|(stem, ext)| !stem.is_empty() && (1..=5).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric()))
}

fn looks_like_command(s: &str) -> bool {
    let first = s.split_whitespace().find(|w| !w.contains('=')).unwrap_or("");
    s.contains(char::is_whitespace) && (COMMANDS.contains(&first) || first.starts_with("./") || first.contains('/'))
}

fn path_state(checkout: &Path, raw: &str) -> (RefState, String) {
    let mut p = raw.trim().trim_start_matches("./").to_string();
    if p.starts_with('/') || p.starts_with('~') || p.contains("://") {
        return (RefState::Unknown, "absolute path or URL".into());
    }
    if let Some((head, tail)) = p.rsplit_once(':') {
        if tail.chars().all(|c| c.is_ascii_digit()) && !tail.is_empty() {
            p = head.to_string();
        }
    }
    if p.split('/').any(|c| c == "..") {
        return (RefState::Unknown, "path outside the repository".into());
    }
    if let Some(i) = p.find(['*', '?', '[', '{']) {
        let dir = p[..i].rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        return if dir.is_empty() || checkout.join(dir).is_dir() {
            (RefState::Live, "glob directory exists".into())
        } else {
            (RefState::Dead, format!("{dir}/ does not exist"))
        };
    }
    if std::fs::symlink_metadata(checkout.join(p.trim_end_matches('/'))).is_ok() {
        (RefState::Live, "exists".into())
    } else {
        (RefState::Dead, "does not exist in the checkout".into())
    }
}

fn read(checkout: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(checkout.join(name)).ok()
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| std::env::split_paths(&paths).any(|d| d.join(program).is_file()))
}

fn command_state(checkout: &Path, raw: &str) -> (RefState, String) {
    let words: Vec<&str> = raw.split_whitespace().skip_while(|w| w.contains('=') && !w.starts_with('-')).collect();
    let Some(&prog) = words.first() else { return (RefState::Unknown, String::new()) };
    let arg = |i: usize| words.get(i).copied().unwrap_or("");
    let script = |name: &str| -> (RefState, String) {
        match read(checkout, "package.json").and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()) {
            Some(v) if v["scripts"].get(name).is_some() => (RefState::Live, "package.json script".into()),
            Some(_) => (RefState::Dead, format!("package.json has no script `{name}`")),
            None => (RefState::Dead, "there is no package.json".into()),
        }
    };
    match prog {
        "npm" | "pnpm" | "yarn" | "bun" if arg(1) == "run" => script(arg(2)),
        "yarn" | "pnpm" if !arg(1).is_empty() && !matches!(arg(1), "install" | "add" | "remove" | "exec" | "dlx" | "test") => script(arg(1)),
        "make" => {
            let target = words.iter().skip(1).find(|w| !w.starts_with('-') && !w.contains('=')).copied();
            let mk = ["Makefile", "makefile", "GNUmakefile"].iter().find_map(|f| read(checkout, f));
            match (mk, target) {
                (None, _) => (RefState::Dead, "there is no Makefile".into()),
                (Some(_), None) => (RefState::Live, "Makefile".into()),
                (Some(m), Some(t)) if m.lines().any(|l| l.split(':').next().is_some_and(|h| h.split_whitespace().any(|x| x == t)) && l.contains(':')) => {
                    (RefState::Live, "Makefile rule".into())
                }
                (Some(_), Some(t)) => (RefState::Dead, format!("the Makefile has no rule `{t}`")),
            }
        }
        "just" => {
            if ["justfile", "Justfile", ".justfile"].iter().any(|f| checkout.join(f).is_file()) {
                (RefState::Live, "justfile".into())
            } else {
                (RefState::Dead, "there is no justfile".into())
            }
        }
        "cargo" => {
            if checkout.join("Cargo.toml").is_file() {
                (RefState::Live, "Cargo.toml".into())
            } else {
                (RefState::Dead, "there is no Cargo.toml".into())
            }
        }
        p if p.starts_with("./") || p.contains('/') => path_state(checkout, p),
        p => {
            if on_path(p) {
                (RefState::Live, "on PATH".into())
            } else {
                (RefState::Dead, format!("`{p}` is not on PATH"))
            }
        }
    }
}

/// Every reference of `knowledge`, checked against `checkout`.
pub fn check(knowledge: &str, checkout: &Path) -> Vec<CheckedRef> {
    let mut out: Vec<CheckedRef> = Vec::new();
    for span in crate::skill_learner::knowledge::code_spans(knowledge) {
        if out.iter().any(|r| r.text == span) {
            continue;
        }
        let (kind, (state, why)) = if looks_like_command(&span) {
            ("command", command_state(checkout, &span))
        } else if looks_like_path(&span) {
            ("path", path_state(checkout, &span))
        } else {
            continue;
        };
        out.push(CheckedRef { text: span, kind: kind.into(), state, why });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_commands_are_checked_against_the_checkout() {
        let d = tempfile::tempdir().unwrap();
        let c = d.path();
        std::fs::create_dir_all(c.join("src/api")).unwrap();
        std::fs::write(c.join("src/api/mod.rs"), "").unwrap();
        std::fs::write(c.join("package.json"), r#"{"scripts":{"check":"x"}}"#).unwrap();
        std::fs::write(c.join("Makefile"), "lint:\n\techo\n").unwrap();
        let k = "Edit `src/api/mod.rs:12` and `src/old/gone.rs`.\nRun `npm run check`, not `npm run test:e2e`.\n\
                 Use `make lint` and `make deploy`. Globs: `src/**/*.rs`, `docs/*.md`. A word: `Result`.\n\
                 ```\n./tools/missing.sh --flag\n```\n";
        let r = check(k, c);
        let state = |t: &str| r.iter().find(|x| x.text == t).map(|x| x.state.clone());
        assert_eq!(state("src/api/mod.rs:12"), Some(RefState::Live));
        assert_eq!(state("src/old/gone.rs"), Some(RefState::Dead));
        assert_eq!(state("npm run check"), Some(RefState::Live));
        assert_eq!(state("npm run test:e2e"), Some(RefState::Dead));
        assert_eq!(state("make lint"), Some(RefState::Live));
        assert_eq!(state("make deploy"), Some(RefState::Dead));
        assert_eq!(state("src/**/*.rs"), Some(RefState::Live));
        assert_eq!(state("docs/*.md"), Some(RefState::Dead));
        assert_eq!(state("./tools/missing.sh --flag"), Some(RefState::Dead));
        assert_eq!(state("Result"), None);
    }
}
