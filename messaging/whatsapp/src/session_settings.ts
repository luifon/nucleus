// The `--settings` value of every Claude Code session the bot starts
// (ADR-049 C4, ruling D4.1): the session's write sandbox with Nucleus's
// status line (`nucleus usage limit-reading`, which records the
// subscription's limit reading and prints the operator's own status line)
// and the skill-use hook of C8 with the workspace named. The Rust builder is
// core/src/session_settings.rs; both are checked against
// core/testdata/session_settings.json. See the Rust module for the
// documentation pages on settings levels and hook merging.

import path from "node:path";

const BINARY = "target/release/nucleus";
const SKILL_HOOK = "tools/stamp-skill-last-used.py";

function quote(s: string): string {
  return `'${s.replace(/'/g, `'\\''`)}'`;
}

export function statusLineCommand(workspace: string): string {
  return `cd ${quote(workspace)} && ${quote(path.join(workspace, BINARY))} usage limit-reading --workspace ${quote(workspace)}`;
}

export function skillHookCommand(workspace: string): string {
  return `python3 ${quote(path.join(workspace, SKILL_HOOK))} --workspace ${quote(workspace)}`;
}

/** The sandbox settings (JSON text) with the Nucleus keys added. A
 *  workspace path that is not absolute adds nothing. */
export function withNucleusSettings(sandboxJson: string, workspace: string): string {
  if (!path.isAbsolute(workspace)) return sandboxJson;
  const obj = JSON.parse(sandboxJson) as Record<string, unknown>;
  obj.statusLine = { type: "command", command: statusLineCommand(workspace) };
  obj.hooks = { PostToolUse: [{ matcher: "Skill", hooks: [{ type: "command", command: skillHookCommand(workspace) }] }] };
  return JSON.stringify(obj);
}
