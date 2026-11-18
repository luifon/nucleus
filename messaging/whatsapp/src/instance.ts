// The test instance (ADR-049 §6 step 2), as the WhatsApp package sees it.
//
// `[instance] test = true` in `nucleus.toml` marks a test instance: a
// complete Nucleus instance on another machine with a copy of the live
// databases, which must act on nothing real. Mirror of
// `nucleus_core::instance` (core/src/instance.rs). In a test instance:
//
// - every session this package starts gets the deny rule CONNECTOR_DENY
//   (`sessionDenyRules`, used by `launchWindow` in claude_session.ts, the one
//   place that builds a session's arguments);
// - the bot runs `nucleus instance check` at start and exits when it fails
//   (`requireInstanceCheck`);
// - the bot opens no WhatsApp connection: the outbound queue is written to a
//   file (`startTransport`, file_transport.ts), and the start-up step that
//   leaves old groups never runs (it runs only on an open connection);
// - the scripts that open their own connection (send, list-groups, check)
//   refuse to run (`exitIfTestInstance`).

import fs from "node:fs";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { parseToml } from "./config.js";

/** The deny rule for the Claude login's connector tools. Claude Code names
 *  the tools of the connectors it fetches itself
 *  `mcp__claude_ai_<server>__<tool>`, and a deny rule may hold a glob in the
 *  tool-name position that must match the whole tool name (Claude Code
 *  documentation, "Configure permissions": "Tool name wildcards", "MCP"). */
export const CONNECTOR_DENY = "mcp__claude_ai_*";

/** Exit status of a script refused in a test instance (EX_CONFIG). */
export const REFUSED_IN_TEST = 78;

/** True when the text of a `nucleus.toml` sets `[instance] test = true`. A
 *  value that is not a boolean counts as a test instance. */
export function markedTestText(text: string): boolean {
  const v = parseToml(text).instance?.test;
  if (v === undefined) return false;
  return v !== false;
}

/** True when `<root>/nucleus.toml` marks a test instance, or exists and
 *  cannot be read. A missing file is false. */
export function markedTest(root: string): boolean {
  let text: string;
  try {
    text = fs.readFileSync(path.join(root, "nucleus.toml"), "utf8");
  } catch (e) {
    return (e as NodeJS.ErrnoException).code !== "ENOENT";
  }
  return markedTestText(text);
}

/** The deny rules a session starts with: `configured`, plus CONNECTOR_DENY
 *  when `test` is true and the list does not hold it. Pure. */
export function withConnectorDeny(configured: readonly string[], test: boolean): string[] {
  const out = [...configured];
  if (test && !out.includes(CONNECTOR_DENY)) out.push(CONNECTOR_DENY);
  return out;
}

/** The deny rules for a session whose working folder is `workspaceRoot`: a
 *  test instance is that folder, NUCLEUS_WORKSPACE_ROOT or the current
 *  folder when any of them is marked. */
export function sessionDenyRules(configured: readonly string[] | undefined, workspaceRoot: string): string[] {
  const roots = [workspaceRoot, process.env.NUCLEUS_WORKSPACE_ROOT, process.cwd()].filter(
    (r): r is string => typeof r === "string" && r.length > 0,
  );
  return withConnectorDeny(configured ?? [], roots.some(markedTest));
}

/** Run `nucleus instance check` in the workspace root. ok is false when the
 *  binary is missing or the check fails. */
export function runInstanceCheck(nucleusBin: string | null, workspaceRoot: string): { ok: boolean; output: string } {
  if (!nucleusBin) {
    return { ok: false, output: "the nucleus binary is not built (target/release/nucleus); the check cannot run" };
  }
  const r = spawnSync(nucleusBin, ["instance", "check"], { cwd: workspaceRoot, encoding: "utf8", timeout: 60_000 });
  const output = `${r.stdout ?? ""}${r.stderr ?? ""}${r.error ? `\n${r.error.message}` : ""}`;
  return { ok: r.status === 0 && !r.error, output };
}

/** In a test instance, exit unless `nucleus instance check` passes. */
export function requireInstanceCheck(test: boolean, nucleusBin: string | null, workspaceRoot: string): void {
  if (!test) return;
  const r = runInstanceCheck(nucleusBin, workspaceRoot);
  if (r.ok) return;
  process.stderr.write(`whatsapp: this test instance may not start:\n${r.output}\n`);
  process.exit(REFUSED_IN_TEST);
}

/** A script that opens its own WhatsApp connection exits in a test
 *  instance. */
export function exitIfTestInstance(workspaceRoot: string, script: string): void {
  if (!markedTest(workspaceRoot)) return;
  process.stderr.write(`whatsapp ${script}: refused, this is a test instance ([instance] test = true) and opens no WhatsApp connection\n`);
  process.exit(REFUSED_IN_TEST);
}

/** Start the bot's outbound transport: the file in a test instance, the
 *  WhatsApp connection otherwise. Exactly one of the two runs. */
export async function startTransport(
  test: boolean,
  start: { connect: () => Promise<void>; fileMode: () => void },
): Promise<"file" | "whatsapp"> {
  if (test) {
    start.fileMode();
    return "file";
  }
  await start.connect();
  return "whatsapp";
}
