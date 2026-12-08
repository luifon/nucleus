// State that an older deployment left behind (ADR-049 S8): the bot refuses
// to start and to open a workspace database while it is present. The files
// are refused by their presence alone; they are never read or removed.
// These checks were part of the restore gate of the update generations,
// which ADR-052 (sixth round) removed.

import fs from "node:fs";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";

/** EX_TEMPFAIL, as the Rust binary exits when it refuses. */
export const STOPPED_BY_LEGACY_STATE = 75;

/** A named refusal for the old machine role or either obsolete deployment file. */
export function legacyStateRefusal(workspaceRoot: string): string | null {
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
  return null;
}

/** Exit with STOPPED_BY_LEGACY_STATE when old deployment state is present. */
export function exitOnLegacyState(workspaceRoot: string, what: string): void {
  const why = legacyStateRefusal(workspaceRoot);
  if (why === null) return;
  process.stderr.write(`whatsapp ${what}: ${why}; not starting\n`);
  process.exit(STOPPED_BY_LEGACY_STATE);
}

/** The workspace root of a database at `<root>/memory/<file>`, else null. */
export function rootOfDb(dbPath: string): string | null {
  const dir = path.dirname(path.resolve(dbPath));
  return path.basename(dir) === "memory" ? path.dirname(dir) : null;
}

/** Open a database after the old-deployment check for its workspace. */
export function openCheckedDb(
  dbPath: string,
  onRefused: (why: string) => never = (why) => {
    process.stderr.write(`whatsapp: ${dbPath} is not opened (${why}); exiting\n`);
    process.exit(STOPPED_BY_LEGACY_STATE);
  },
): DatabaseSync {
  const root = rootOfDb(dbPath);
  const why = root === null ? null : legacyStateRefusal(root);
  if (why !== null) onRefused(why);
  const db = new DatabaseSync(dbPath);
  db.exec(`PRAGMA journal_mode = WAL;`);
  return db;
}
