//! Delete guard: ADR-041 layer 1, a Claude Code `PreToolUse` hook for the
//! Bash tool.
//!
//! The hook parses each command with a bash parser, finds every delete form
//! of ADR-041 §1.2, runs the dry run itself and refuses the first attempt
//! with the exact list and a token. A second attempt that carries the token
//! runs only when the list computed again is the same. Lists that need the
//! operator (more than 20 items, paths outside the allowed folders, protected
//! top-level folders, targets that cannot be listed) go to the ADR-040
//! integration point in `approval`, which grants nothing until ADR-040 is
//! built.
//!
//! Entry points: `nucleus delete-guard hook` (reads the hook JSON on stdin)
//! and `nucleus delete-guard check` (one command from the terminal). The
//! committed wrapper `tools/hooks/delete-guard.sh` runs the hook and turns
//! every failure into a refusal.

pub mod approval;
pub mod dryrun;
pub mod guard;
pub mod inline;
pub mod model;
pub mod policy;
pub mod runner;
pub mod sql;
pub mod walk;
pub mod words;

#[cfg(test)]
mod tests;

use guard::{Decision, Input};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};

const USAGE: &str = "\
nucleus delete-guard — dry run before any delete (ADR-041)

Usage:
  nucleus delete-guard hook
      Read a Claude Code PreToolUse JSON object on stdin. Print nothing to
      let the command run, or a JSON deny decision.
  nucleus delete-guard check [--cwd <dir>] [--session <id>] -- <command>
      Decide one command and print the decision. Exit 0 = passes, 1 = refused.
";

fn home() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".into())
}

/// The hook's decision for one PreToolUse JSON input.
pub fn hook_decision(input: &str, home: &Path, runner: &dyn runner::Runner) -> Decision {
    let v: serde_json::Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(e) => return Decision::Deny(format!("Delete guard (ADR-041): the hook input is not valid JSON ({e}); the command has not run.")),
    };
    if v.get("tool_name").and_then(|t| t.as_str()) != Some("Bash") {
        return Decision::Pass;
    }
    let Some(command) = v.pointer("/tool_input/command").and_then(|c| c.as_str()) else {
        return Decision::Deny("Delete guard (ADR-041): the hook input has no tool_input.command; the command has not run.".into());
    };
    let cwd = match v.get("cwd").and_then(|c| c.as_str()) {
        Some(c) if c.starts_with('/') => PathBuf::from(c),
        _ => return Decision::Deny(
            "Delete guard (ADR-041): the hook input has no absolute cwd; the command has not run."
                .into(),
        ),
    };
    let session = v.get("session_id").and_then(|s| s.as_str());
    let policy = policy::Policy::for_session(&cwd, home, policy::load_config(home));
    guard::decide(
        &Input {
            command,
            cwd: &cwd,
            home,
            session_id: session,
        },
        &policy,
        runner,
    )
}

/// The JSON Claude Code reads from a PreToolUse hook that refuses a call.
pub fn deny_json(reason: &str) -> String {
    serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }
    })
    .to_string()
}

/// `nucleus delete-guard <sub>`; returns the process exit code.
pub fn run(args: Vec<OsString>) -> i32 {
    let args: Vec<String> = args
        .into_iter()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let outcome = std::panic::catch_unwind(|| run_inner(&args));
    match outcome {
        Ok(code) => code,
        Err(_) => {
            // A guard that fails refuses; it never lets the command through.
            println!("{}", deny_json("Delete guard (ADR-041): the guard failed while checking this command; the command has not run."));
            0
        }
    }
}

fn run_inner(args: &[String]) -> i32 {
    let runner = runner::System::default();
    match args.first().map(String::as_str) {
        Some("hook") => {
            let mut input = String::new();
            if let Err(e) = std::io::stdin().read_to_string(&mut input) {
                println!(
                    "{}",
                    deny_json(&format!(
                        "Delete guard (ADR-041): cannot read the hook input ({e})."
                    ))
                );
                return 0;
            }
            let decision = match home() {
                Ok(h) => hook_decision(&input, &h, &runner),
                Err(e) => Decision::Deny(format!(
                    "Delete guard (ADR-041): {e}; the command has not run."
                )),
            };
            if let Decision::Deny(reason) = decision {
                println!("{}", deny_json(&reason));
            }
            0
        }
        Some("check") => {
            let mut cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
            let mut session = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--cwd" if i + 1 < args.len() => {
                        cwd = PathBuf::from(&args[i + 1]);
                        i += 2;
                    }
                    "--session" if i + 1 < args.len() => {
                        session = Some(args[i + 1].clone());
                        i += 2;
                    }
                    "--" => {
                        i += 1;
                        break;
                    }
                    _ => break,
                }
            }
            let command = args[i..].join(" ");
            if command.is_empty() {
                eprint!("{USAGE}");
                return 2;
            }
            let home = match home() {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            let policy = policy::Policy::for_session(&cwd, &home, policy::load_config(&home));
            let input = Input {
                command: &command,
                cwd: &cwd,
                home: &home,
                session_id: session.as_deref(),
            };
            match guard::decide(&input, &policy, &runner) {
                Decision::Pass => {
                    println!("pass");
                    0
                }
                Decision::Deny(reason) => {
                    println!("refused\n{reason}");
                    1
                }
            }
        }
        Some("-h" | "--help" | "help") => {
            print!("{USAGE}");
            0
        }
        _ => {
            eprint!("{USAGE}");
            2
        }
    }
}
