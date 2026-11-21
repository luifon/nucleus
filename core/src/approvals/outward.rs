//! The send-gate classification for tool calls from Nucleus sessions.
//! Only the code-owned read forms below bypass the outward-action permit.

use std::time::Duration;

use super::resolve::{command_of, mcp_parts};

/// One outward class and its maximum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outward {
    pub class: &'static str,
    /// A long act (a git push, a gh write): its maximum is
    /// [`LONG_TOOL_MAX`]; an ordinary act's is `[swarm] act_max`.
    pub long: bool,
    /// The key of a long act's request (the tool and its input).
    pub key: String,
}

/// The maximum of a long tool call (git push, gh write), as the code's own.
pub const LONG_TOOL_MAX: Duration = crate::config::SWARM_LONG_ACT_MAX;

const TOOL_READS: &[&str] = &[
    "Read", "Grep", "Glob",
    "mcp__claude_ai_Gmail__search_threads",
    "mcp__claude_ai_Google_Calendar__list_events",
    "mcp__claude_ai_Google_Drive__search_files",
    "mcp__playwright__browser_snapshot",
];

const FILE_READS: &[&str] = &[
    "cat", "less", "more", "head", "tail", "grep", "egrep", "fgrep", "rg", "ls", "stat", "wc", "file",
    "diff", "cmp", "md5sum", "sha256sum", "sha1sum", "shasum", "du", "test", "[", "realpath",
    "readlink", "basename", "dirname", "echo", "printf", "true",
];

const GIT_READS: &[&str] = &["diff", "log", "show", "status", "blame"];
const NUCLEUS_READS: &[(&str, &str)] = &[
    ("tasks", "list"), ("tasks", "status"), ("tasks", "output"),
    ("work", "list"), ("work", "show"), ("swarm", "status"),
];
const GH_READS: &[(&str, &str)] = &[
    ("pr", "view"), ("pr", "list"), ("repo", "view"), ("issue", "view"),
];

/// The shell read forms are shared with the protected-file checks.
pub(super) fn shell_read_form(program: &str, args: &[&str]) -> bool {
    let has_option = |blocked: &[&str]| args.iter().any(|arg| {
        blocked.iter().any(|option| *arg == *option || arg.strip_prefix(*option).is_some_and(|rest| rest.starts_with('=')))
    });
    let pair = || args.first().copied().zip(args.get(1).copied());
    match program {
        "git" => args.first().is_some_and(|verb| GIT_READS.contains(verb))
            && !has_option(&["--ext-diff", "--textconv", "--output", "--paginate"]),
        "gh" => pair().is_some_and(|verbs| GH_READS.contains(&verbs)),
        "nucleus" => matches!(args, ["--version"] | ["--help"])
            || pair().is_some_and(|verbs| NUCLEUS_READS.contains(&verbs)),
        "rg" => !has_option(&["--pre", "--pre-glob", "--hostname-bin"]),
        "less" => !args.iter().any(|arg| arg.starts_with('-') && *arg != "--"),
        other => FILE_READS.contains(&other),
    }
}

/// The outward class of a tool call. An unrecognized call is outward.
pub fn classify(tool: &str, input: &serde_json::Value) -> Option<Outward> {
    use super::shell;

    if TOOL_READS.contains(&tool) {
        return None;
    }
    let outward = |class, long| Some(Outward { class, long, key: format!("{tool}:{input}") });
    if let Some((server, name)) = mcp_parts(tool) {
        return if server == "playwright" && name.starts_with("browser_") {
            outward("browser", false)
        } else {
            outward("connector", false)
        };
    }
    let Some(command) = command_of(tool, input) else {
        return outward("tool", false);
    };
    let Ok(analysis) = shell::analyze(command) else {
        return outward("shell", false);
    };
    let mut all_read = analysis.single && analysis.opaque.is_empty() && analysis.interpreted.is_empty()
        && !analysis.commands.is_empty();
    let mut class = "shell";
    for command in &analysis.commands {
        let parsed = command.argv.iter().map(shell::Arg::lit).collect::<Option<Vec<_>>>();
        let Some(words) = parsed else { all_read = false; continue };
        let Some((program, args)) = words.split_first() else { all_read = false; continue };
        if *program == "git" && args.first() == Some(&"push") {
            return outward("git push", true);
        }
        if *program == "gh" && !shell_read_form(program, args) {
            return outward("gh write", true);
        }
        if args.iter().map(|word| shell::program_name(word))
            .any(|name| matches!(name.as_str(), "send.ts" | "ack.ts" | "enqueue-media.ts"))
        {
            class = "send script";
        }
        all_read &= shell_read_form(program, args)
            && command.assigns.is_empty() && command.writes.is_empty()
            && command.write_words.is_empty() && command.other_redirects.is_empty()
            && !command.nested;
    }
    if all_read { None } else { outward(class, false) }
}

/// The code-owned refusal (ruling on S3-01).
pub const WAITS_TEXT: &str = "not the primary now: this action waits";

/// Authorize an outward tool. The only executor that accepts a checked
/// timeout here is Bash. A tool with no executor bound waits for an
/// operator-run call rather than receiving a permit it could outlive.
pub fn authorize(ws: &std::path::Path, tool: &str, input: &serde_json::Value) -> Result<Option<u64>, String> {
    use crate::swarm::gate::{act, act_long, Action, ActionKind};
    let Some(outward) = classify(tool, input) else { return Ok(None) };
    let permit = if outward.long {
        act_long(ws, &Action { kind: ActionKind::SessionToolCall, max: LONG_TOOL_MAX }, &outward.key)
    } else {
        let max = crate::swarm::role::Local::load(ws).ok()
            .and_then(|local| local.cfg.timing().ok())
            .map_or(Duration::from_secs(40), |timing| timing.act_max);
        act(ws, &Action { kind: ActionKind::SessionToolCall, max })
    }.map_err(|error| format!("{WAITS_TEXT} ({}: {error:#})", outward.class))?;
    if permit.deadline().is_none() {
        return Ok(None);
    }
    if tool != "Bash" || command_of(tool, input).is_none() {
        return Err("This session tool has no enforceable execution deadline and cannot run with swarm enabled.".into());
    }
    let max_ms = permit.max().as_millis() as u64;
    let requested = input.get("timeout").and_then(serde_json::Value::as_u64).filter(|ms| *ms > 0);
    Ok(Some(requested.map_or(max_ms, |ms| ms.min(max_ms))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_read_allowlist_entry_is_explicitly_exempt() {
        for tool in TOOL_READS { assert!(classify(tool, &json!({})).is_none(), "{tool}"); }
        for program in FILE_READS { assert!(shell_read_form(program, &[]), "{program}"); }
        for verb in GIT_READS { assert!(shell_read_form("git", &[verb]), "{verb}"); }
        for (program, verbs) in [("nucleus", NUCLEUS_READS), ("gh", GH_READS)] {
            for (family, verb) in verbs {
                assert!(shell_read_form(program, &[family, verb]), "{program} {family} {verb}");
            }
        }
    }

    #[test]
    fn the_outward_classes() {
        let c = |t: &str, i: serde_json::Value| classify(t, &i).map(|o| (o.class, o.long));
        assert_eq!(c("mcp__claude_ai_Gmail__send_message", json!({})), Some(("connector", false)));
        assert_eq!(c("mcp__claude_ai_Google_Calendar__create_event", json!({})), Some(("connector", false)));
        assert_eq!(c("mcp__claude_ai_Google_Drive__share_file", json!({})), Some(("connector", false)));
        assert_eq!(c("mcp__claude_ai_Gmail__search_threads", json!({})), None, "a read");
        assert_eq!(c("mcp__claude_ai_Google_Calendar__list_events", json!({})), None);
        assert_eq!(c("mcp__playwright__browser_click", json!({})), Some(("browser", false)));
        assert_eq!(c("mcp__playwright__browser_snapshot", json!({})), None);
        assert_eq!(c("Bash", json!({"command": "node messaging/whatsapp/dist/send.ts --to x"})), Some(("send script", false)));
        assert_eq!(c("Bash", json!({"command": "git push origin main"})), Some(("git push", true)));
        assert_eq!(c("Bash", json!({"command": "gh pr create --title x"})), Some(("gh write", true)));
        assert_eq!(c("Bash", json!({"command": "gh pr view 3"})), None);
        assert_eq!(c("Bash", json!({"command": "git status"})), None);
        assert_eq!(c("Read", json!({"file_path": "x"})), None);
    }
}

#[cfg(test)]
#[test]
fn unknown_tools_and_unclassified_shell_forms_are_outward() {
    use serde_json::json;
    for (tool, input) in [
        ("mcp__fixture__get_result", json!({})),
        ("mcp__claude_ai_Gmail__search_mutable_entries", json!({})),
        ("Bash", json!({"command": "fixture-publish"})),
        ("Bash", json!({"command": "printf hello > fixture.txt"})),
        ("Bash", json!({"command": "nucleus tasks start --title fixture"})),
    ] {
        assert!(classify(tool, &input).is_some(), "{tool} {input}");
    }
}
