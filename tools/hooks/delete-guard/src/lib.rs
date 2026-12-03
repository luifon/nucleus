//! Delete guard: ADR-041 layer 1, a Claude Code `PreToolUse` hook for the
//! Bash tool.
//!
//! The hook parses each command with a bash parser, finds every delete form
//! of ADR-041 §1.2, runs the dry run itself and refuses the first attempt
//! with the exact list and a token. A second attempt that carries the token
//! runs only when the list computed again is the same. Lists that need the
//! operator (more than 20 items, paths outside the allowed folders, protected
//! top-level folders, targets that cannot be listed) go to the ADR-040
//! integration point in `approval`, which records an approval request with
//! `nucleus approvals request --kind delete` and lets the command run once
//! the operator approved exactly that command, folder, session and list.
//!
//! Entry points: the `delete-guard` binary of this crate (installed with the
//! wrapper under `~/.local/share/nucleus/hooks/`) and `nucleus delete-guard`,
//! with the subcommands `hook` (reads the hook JSON on stdin) and `check`
//! (one command from the terminal). The wrapper `tools/hooks/delete-guard.sh`
//! runs the hook and turns every failure into a refusal.

pub mod approval;
pub mod deadline;
pub mod docker;
pub mod dryrun;
pub mod emulate;
pub mod find;
pub mod fsx;
pub mod gitro;
pub mod guarded;
pub mod glob;
pub mod guard;
pub mod inline;
pub mod model;
pub mod overwrite;
pub mod policy;
pub mod sql;
pub mod tokens;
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
  delete-guard hook
      Read a Claude Code PreToolUse JSON object on stdin. Print nothing to
      let the command run, or a JSON deny decision.
  delete-guard check [--cwd <dir>] [--session <id>] -- <command>
      Decide one command and print the decision. Exit 0 = passes, 1 = refused.
";

fn home() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".into())
}

/// The hook's decision for one PreToolUse JSON input.
pub fn hook_decision(input: &str, home: &Path) -> Decision {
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
    let mut policy = policy::Policy::for_session(&cwd, home, policy::load_config(home));
    policy.restrict_to_interactive_operator();
    let state = tokens::default_dir(home);
    guard::decide(
        &Input {
            command,
            cwd: &cwd,
            home,
            session_id: session,
            state_dir: &state,
        },
        &policy,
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

/// `delete-guard <sub>` / `nucleus delete-guard <sub>`; returns the process
/// exit code.
///
/// The decision runs on a worker thread. If it does not finish within
/// `deadline::HARD_LIMIT`, the hook prints a refusal and exits; a panic is a
/// refusal too. The guard therefore always answers before the hook entry's
/// own timeout, and never answers "pass" without a finished decision
/// (finding H14).
pub fn run(args: Vec<OsString>) -> i32 {
    let args: Vec<String> = args
        .into_iter()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let hook = args.first().map(String::as_str) == Some("hook");
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("delete-guard".into())
        .spawn(move || {
            let outcome = std::panic::catch_unwind(|| run_inner(&args));
            let _ = tx.send(outcome);
        });
    if worker.is_err() {
        println!("{}", deny_json("Delete guard (ADR-041): the guard could not start; the command has not run."));
        return 0;
    }
    match rx.recv_timeout(deadline::HARD_LIMIT) {
        Ok(Ok(code)) => code,
        Ok(Err(_)) => {
            // A guard that fails refuses; it never lets the command through.
            println!("{}", deny_json("Delete guard (ADR-041): the guard failed while checking this command; the command has not run."));
            0
        }
        Err(_) => {
            let text = format!(
                "Delete guard (ADR-041): the guard did not decide within {}s; the command has not run. Split it into smaller commands.",
                deadline::HARD_LIMIT.as_secs()
            );
            if hook {
                println!("{}", deny_json(&text));
            } else {
                println!("refused\n{text}");
            }
            use std::io::Write;
            let _ = std::io::stdout().flush();
            // Exit now: the worker may be blocked in a system call.
            std::process::exit(if hook { 0 } else { 1 });
        }
    }
}

fn run_inner(args: &[String]) -> i32 {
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
                Ok(h) => hook_decision(&input, &h),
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
            let mut policy = policy::Policy::for_session(&cwd, &home, policy::load_config(&home));
            policy.restrict_to_interactive_operator();
            let state = tokens::default_dir(&home);
            let input = Input {
                command: &command,
                cwd: &cwd,
                home: &home,
                session_id: session.as_deref(),
                state_dir: &state,
            };
            match guard::decide(&input, &policy) {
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
