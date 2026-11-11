// The ADR-043 restore gate, as the WhatsApp scripts see it (ADR-047).
//
// `memory/restore-in-progress.json` exists while a rollback restores the
// databases, and stays on a machine the control plane moved out of (`nucleus
// deploy move export`): that machine is fenced. The Rust binary refuses its
// commands at start (`restore_gate::check`); the bot and the direct send
// script do the same here, so a bot started by mistake on the old machine
// neither writes the moved databases nor connects (it would have no login
// state there either: the move takes it along).

import fs from "node:fs";
import path from "node:path";

export const GATE_PATH = "memory/restore-in-progress.json";
/** EX_TEMPFAIL, as the Rust writers exit when the gate closes. */
export const STOPPED_BY_GATE = 75;

/** The reason the gate is closed under `workspaceRoot`, or null when it is open. */
export function gateClosed(workspaceRoot: string): string | null {
  const p = path.join(workspaceRoot, GATE_PATH);
  let text: string;
  try {
    text = fs.readFileSync(p, "utf8");
  } catch (e) {
    if ((e as NodeJS.ErrnoException).code === "ENOENT") return null;
    return `${p} cannot be read`;
  }
  try {
    const g = JSON.parse(text) as { txn?: string; since?: string; reason?: string };
    return `${g.txn ?? "unknown"} since ${g.since ?? "?"}: ${g.reason ?? ""}`.trim();
  } catch {
    return `${p} cannot be parsed`;
  }
}

/** Exit with STOPPED_BY_GATE when the gate is closed. */
export function exitWhileGateClosed(workspaceRoot: string, what: string): void {
  const why = gateClosed(workspaceRoot);
  if (why === null) return;
  process.stderr.write(`whatsapp ${what}: the restore gate is closed (${why}); not starting\n`);
  process.exit(STOPPED_BY_GATE);
}
