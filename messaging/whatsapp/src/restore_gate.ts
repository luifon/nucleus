// The ADR-043 restore gate and the ADR-047 move fence, as the WhatsApp
// scripts see them.
//
// `memory/restore-in-progress.json` exists while a rollback restores the
// databases (or a control-plane move copies them); `memory/move-fence.json`
// exists on a machine the control plane moved out of, or that an import is
// moving into (`nucleus deploy move`): that machine is fenced. The Rust
// binary refuses its commands at start (`restore_gate::check`); the bot and
// every WhatsApp script do the same here, so a bot started by mistake on the
// old machine neither writes the moved databases nor connects (it would have
// no login state there either: the move takes it along).
//
// A machine the control plane left for good (`nucleus deploy move retire`)
// carries `memory/control-plane-elsewhere.json` (ADR-047 review N-M4). The
// WhatsApp package is all control plane, so that marker counts as a closed
// gate here too: a script run on the retired node fails loudly instead of
// queueing a message nothing would ever send.
//
// Every database the package opens under `<root>/memory/` goes through
// `openGatedDb`, which checks the gate AFTER the file is open (review M1): a
// process that saw the gate open had the file open before the gate closed,
// so the move's open-file check, or its data_version check after the copy,
// sees it. A process that sees the gate closed exits at once with 75, as the
// Rust writers do.

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";

export const GATE_PATH = "memory/restore-in-progress.json";
export const FENCE_PATH = "memory/move-fence.json";
export const ELSEWHERE_PATH = "memory/control-plane-elsewhere.json";
/** EX_TEMPFAIL, as the Rust writers exit when the gate closes. */
export const STOPPED_BY_GATE = 75;

function readMarker(p: string, describe: (v: Record<string, unknown>) => string): string | null {
  let text: string;
  try {
    text = fs.readFileSync(p, "utf8");
  } catch (e) {
    if ((e as NodeJS.ErrnoException).code === "ENOENT") return null;
    return `${p} cannot be read`;
  }
  try {
    return describe(JSON.parse(text) as Record<string, unknown>);
  } catch {
    return `${p} cannot be parsed`;
  }
}

/** The reason the gate (or the move fence) is closed under `workspaceRoot`, or null when both are open. */
export function gateClosed(workspaceRoot: string): string | null {
  const gate = readMarker(path.join(workspaceRoot, GATE_PATH), (g) =>
    `${g.txn ?? "unknown"} since ${g.since ?? "?"}: ${g.reason ?? ""}`.trim(),
  );
  if (gate !== null) return gate;
  const fence = readMarker(path.join(workspaceRoot, FENCE_PATH), (f) =>
    `move-${f.direction ?? "unknown"}-${f.move_id ?? "unknown"} since ${f.since ?? "?"}: ${f.reason ?? ""}`.trim(),
  );
  if (fence !== null) return fence;
  return readMarker(path.join(workspaceRoot, ELSEWHERE_PATH), (e) =>
    `the control plane runs on ${e.peer ?? "unknown"} since move ${e.move_id ?? "unknown"}; run this there`,
  );
}

/** Exit with STOPPED_BY_GATE when the gate is closed. */
export function exitWhileGateClosed(workspaceRoot: string, what: string): void {
  const why = gateClosed(workspaceRoot);
  if (why === null) return;
  process.stderr.write(`whatsapp ${what}: the restore gate is closed (${why}); not starting\n`);
  process.exit(STOPPED_BY_GATE);
}

/** The workspace root of a database at `<root>/memory/<file>`, else null. */
export function rootOfDb(dbPath: string): string | null {
  const dir = path.dirname(path.resolve(dbPath));
  return path.basename(dir) === "memory" ? path.dirname(dir) : null;
}

/** The takeover half's per-machine folder (ADR-049 §2): it exists only
 *  where the reporter ran with `[swarm] enabled` on. */
export const SWARM_DIR = "memory/swarm";
/** Exit status of `nucleus swarm writes` for "not this node's to write". */
export const NOT_PRIMARY = 75;

/** ADR-049 S4: why this node may not write the database `dbPath`, or null.
 *  With no `memory/swarm` folder the swarm never ran here and nothing is
 *  asked (as before). Otherwise the Rust binary decides, with the same rule
 *  and the same shared list as every Rust open (`nucleus swarm writes`);
 *  a binary that cannot be found or does not answer refuses (fail closed). */
export function swarmRefusal(workspaceRoot: string, dbPath: string): string | null {
  if (!fs.existsSync(path.join(workspaceRoot, SWARM_DIR))) return null;
  const bin = ["target/release/nucleus", "target/debug/nucleus"]
    .map((p) => path.join(workspaceRoot, p))
    .find((p) => fs.existsSync(p));
  if (!bin) return "the swarm folder exists and no nucleus binary is built to decide the role";
  try {
    execFileSync(bin, ["swarm", "writes", path.basename(dbPath)], {
      cwd: workspaceRoot,
      env: { ...process.env, NUCLEUS_WORKSPACE_ROOT: workspaceRoot },
      stdio: ["ignore", "ignore", "pipe"],
      timeout: 15_000,
    });
    return null;
  } catch (e) {
    const err = e as { status?: number | null; stderr?: Buffer | string };
    const text = String(err.stderr ?? "").trim();
    if (err.status === NOT_PRIMARY) return text || "this node is not the primary";
    return `the role could not be decided (${text || "nucleus swarm writes failed"})`;
  }
}

/** Open a database, then check the gate of its workspace (review M1) and,
 *  ADR-049 S4, the node's role for a shared database. */
export function openGatedDb(
  dbPath: string,
  onClosed: (why: string) => never = (why) => {
    process.stderr.write(`whatsapp: ${dbPath} is not written (${why}); exiting\n`);
    process.exit(STOPPED_BY_GATE);
  },
): DatabaseSync {
  const root = rootOfDb(dbPath);
  // The role first, before the open can create the file.
  const role = root === null ? null : swarmRefusal(root, dbPath);
  if (role !== null) onClosed(role);
  const db = new DatabaseSync(dbPath);
  const why = root === null ? null : gateClosed(root);
  if (why !== null) {
    db.close();
    onClosed(why);
  }
  return db;
}
