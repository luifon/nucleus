//! Send-gate check for connector calls from sessions Nucleus starts.

use std::path::Path;

const LOCAL_TOOLS: &[&str] = &[
    "Read", // Read a local file.
    "Write", // Write a local file.
    "Edit", // Edit a local file.
    "Glob", // Find local paths.
    "Grep", // Search local files.
    "Bash", // Run a command inside the session sandbox.
    "NotebookEdit", // Edit a local notebook.
    "TaskCreate", // Create an in-session task.
    "TaskGet", // Read an in-session task.
    "TaskList", // List in-session tasks.
    "TaskUpdate", // Update an in-session task.
    "TodoWrite", // Update the in-session todo list.
    "EnterPlanMode", // Enter planning mode in this session.
    "ExitPlanMode", // Leave planning mode in this session.
    "Agent", // Start a subagent in this session.
];

const CONNECTOR_READS: &[&str] = &[
    "mcp__claude_ai_Gmail__search_threads",
    "mcp__claude_ai_Google_Calendar__list_events",
    "mcp__claude_ai_Google_Drive__search_files",
    "mcp__playwright__browser_snapshot",
    "WebFetch",
    "WebSearch",
];

pub fn needs_permit(tool: &str) -> bool {
    !LOCAL_TOOLS.contains(&tool) && !CONNECTOR_READS.contains(&tool)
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
            "WebFetch",
            "WebSearch",
        ]);
    }

    #[test]
    fn the_local_tool_allowlist_matches_its_snapshot() {
        assert_eq!(LOCAL_TOOLS, [
            "Read", "Write", "Edit", "Glob", "Grep", "Bash", "NotebookEdit",
            "TaskCreate", "TaskGet", "TaskList", "TaskUpdate", "TodoWrite",
            "EnterPlanMode", "ExitPlanMode", "Agent",
        ]);
    }

    #[test]
    fn local_tools_and_exact_reads_pass_other_tools_need_a_permit() {
        for tool in LOCAL_TOOLS.iter().chain(CONNECTOR_READS) {
            assert!(!needs_permit(tool), "{tool}");
        }
        for tool in ["mcp__claude_ai_Gmail__send_message",
                     "mcp__claude_ai_Google_Drive__search_files_extra",
                     "mcp__playwright__browser_click", "mcp__unknown__tool",
                     "unknown-local-tool"] {
            assert!(needs_permit(tool), "{tool}");
        }
    }
    macro_rules! requires_permit {
        ($test:ident, $name:literal) => {
            #[test]
            fn $test() {
                assert!(needs_permit($name), "{}", $name);
            }
        };
    }

    requires_permit!(cross_session_messages_need_a_permit, "SendMessage");
    requires_permit!(remote_triggers_need_a_permit, "RemoteTrigger");
    requires_permit!(push_notifications_need_a_permit, "PushNotification");
    requires_permit!(artifact_publication_needs_a_permit, "Artifact");
    requires_permit!(websocket_monitoring_needs_a_permit, "Monitor");

}
