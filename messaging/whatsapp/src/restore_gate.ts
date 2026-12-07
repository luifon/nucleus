// The restore/install gate and the takeover writer checks.
// Obsolete deployment markers refuse start by presence alone (ADR-049 S8).

import fs from "node:fs";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";

export const GATE_PATH = "memory/restore-in-progress.json";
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

/** A named refusal for either obsolete deployment file; never interpret its contents. */
export function gateClosed(workspaceRoot: string): string | null {
  let oldRole=Object.hasOwn(process.env,"NUCLEUS_MACHINE_ROLE");
  try { oldRole ||= /^\s*(?:export\s+)?NUCLEUS_MACHINE_ROLE\s*=/m.test(fs.readFileSync(path.join(workspaceRoot,".env"),"utf8")); }
  catch (e) { if ((e as NodeJS.ErrnoException).code !== "ENOENT") return "LegacyMachineRole: cannot check workspace .env"; }
  if (oldRole) return "LegacyMachineRole: NUCLEUS_MACHINE_ROLE is no longer used; remove it from .env and the process environment after checking the actual writer";
  for (const name of ["memory/move-fence.json", "memory/control-plane-elsewhere.json"]) {
    const file = path.join(workspaceRoot, name);
    try {
      fs.lstatSync(file);
      return `LegacyMoveState: ${file} remains; check the old deployment and remove this file before starting Nucleus`;
    } catch (e) {
      if ((e as NodeJS.ErrnoException).code !== "ENOENT") return `LegacyMoveState: cannot check ${file}`;
    }
  }
  return readMarker(path.join(workspaceRoot, GATE_PATH), (g) =>
    `${g.txn ?? "unknown"} since ${g.since ?? "?"}: ${g.reason ?? ""}`.trim(),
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

/** Open a database and check the restore gate for its workspace. */
export function openGatedDb(
  dbPath: string,
  onClosed: (why: string) => never = (why) => {
    process.stderr.write(`whatsapp: ${dbPath} is not written (${why}); exiting\n`);
    process.exit(STOPPED_BY_GATE);
  },
): DatabaseSync {
  const root = rootOfDb(dbPath);
  const db = new DatabaseSync(dbPath);
  const why = root === null ? null : gateClosed(root);
  if (why !== null) {
    db.close();
    onClosed(why);
  }
  db.exec(`PRAGMA journal_mode = WAL;`);
  return db;
}
