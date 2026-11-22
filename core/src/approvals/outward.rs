//! Send-gate check for connector calls from sessions Nucleus starts.

use std::path::Path;

const CONNECTOR_READS: &[&str] = &[
    "mcp__claude_ai_Gmail__search_threads",
    "mcp__claude_ai_Google_Calendar__list_events",
    "mcp__claude_ai_Google_Drive__search_files",
    "mcp__playwright__browser_snapshot",
];

pub fn needs_permit(tool: &str) -> bool {
    (tool.starts_with("mcp__") || matches!(tool, "WebFetch" | "WebSearch")) && !CONNECTOR_READS.contains(&tool)
}

pub const WAITS_TEXT: &str = "not the primary now: this action waits";

pub fn authorize(ws: &Path) -> Result<(), String> {
    use crate::swarm::gate::{act_at_max, ActionKind};
    act_at_max(ws, ActionKind::SessionToolCall)
        .map(|_| ())
        .map_err(|error| format!("{WAITS_TEXT} (connector: {error:#})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_connector_read_allowlist_matches_its_snapshot() {
        assert_eq!(CONNECTOR_READS, [
            "mcp__claude_ai_Gmail__search_threads",
            "mcp__claude_ai_Google_Calendar__list_events",
            "mcp__claude_ai_Google_Drive__search_files",
            "mcp__playwright__browser_snapshot",
        ]);
    }

    #[test]
    fn local_tools_and_exact_reads_pass_other_tools_need_a_permit() {
        let local = ["Read", "Write", "Edit", "Bash", "Grep", "Glob", "Agent", "unknown-local-tool"];
        for tool in local.iter().chain(CONNECTOR_READS) {
            assert!(!needs_permit(tool), "{tool}");
        }
        for tool in ["mcp__claude_ai_Gmail__send_message",
                     "mcp__claude_ai_Google_Drive__search_files_extra",
                     "mcp__playwright__browser_click", "WebFetch", "mcp__unknown__tool"] {
            assert!(needs_permit(tool), "{tool}");
        }
    }
}
