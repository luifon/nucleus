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

/** The role file the Rust side writes in the same locked step that stores
 *  a decider answer (`swarm::state`, fix round H4). */
export const WRITES_FILE = "memory/swarm/writes.json";
/** The longest time a write may rely on a role read earlier: the bound on
 *  a write after this node stopped being the writer (fix round H4). */
export const ROLE_STALE_MS = 1000;

const roleCache = new Map<string, { at: number; refusal: string | null }>();

/** The role of one database from the role file; without the file (a node
 *  whose reporter has not stored an answer since the upgrade) the Rust
 *  binary decides, as at open. */
function readRole(workspaceRoot: string, name: string): string | null {
  let text: string;
  try {
    text = fs.readFileSync(path.join(workspaceRoot, WRITES_FILE), "utf8");
  } catch (e) {
    if ((e as NodeJS.ErrnoException).code === "ENOENT") return swarmRefusal(workspaceRoot, path.join(workspaceRoot, "memory", name));
    return "the role file cannot be read";
  }
  let w: { writable?: unknown; primary?: unknown; term?: unknown; shared?: unknown };
  try {
    w = JSON.parse(text) as typeof w;
  } catch {
    return "the role file cannot be parsed";
  }
  if (!Array.isArray(w.shared)) return "the role file has no shared list";
  if (!w.shared.includes(name)) return null;
  if (w.writable === true) return recordMark(workspaceRoot, w.term);
  return `this node is a worker; the primary is ${typeof w.primary === "string" ? w.primary : "nobody"} (term ${String(w.term ?? "?")}): shared databases are read-only here`;
}

const markedTerms = new Set<string>();

/** Fix round of S4b, F5: before the first write of a term, record the
 *  durable mark "wrote as primary in this term" through the Rust side
 *  (`nucleus swarm mark`, under the role lock); a mark that cannot be
 *  recorded refuses the write. Once per term per process. */
function recordMark(workspaceRoot: string, term: unknown): string | null {
  const key = `${workspaceRoot}\0${String(term)}`;
  if (markedTerms.has(key)) return null;
  const bin = ["target/release/nucleus", "target/debug/nucleus"].map((p) => path.join(workspaceRoot, p)).find((p) => fs.existsSync(p));
  if (!bin) return "no nucleus binary is built to record the write mark";
  try {
    execFileSync(bin, ["swarm", "mark"], {
      cwd: workspaceRoot,
      env: { ...process.env, NUCLEUS_WORKSPACE_ROOT: workspaceRoot },
      stdio: ["ignore", "ignore", "pipe"],
      timeout: 15_000,
    });
  } catch (e) {
    const err = e as { stderr?: Buffer | string };
    return `the write mark could not be recorded (${String(err.stderr ?? "").trim() || "nucleus swarm mark failed"})`;
  }
  markedTerms.add(key);
  return null;
}

/** ADR-049 S4 fix round H4: the one check of every write to a database
 *  of the workspace: why this node may not write it now, or null. With no
 *  `memory/swarm` folder the swarm never ran here (null). The role is read
 *  at most `ROLE_STALE_MS` before the write. */
export function sharedWriteRefusal(workspaceRoot: string, dbPath: string, now: number = Date.now(), fresh = false): string | null {
  if (!fs.existsSync(path.join(workspaceRoot, SWARM_DIR))) return null;
  const name = path.basename(dbPath);
  const key = `${workspaceRoot}\0${name}`;
  const cached = roleCache.get(key);
  if (!fresh && cached !== undefined && now - cached.at < ROLE_STALE_MS && now >= cached.at) return cached.refusal;
  const refusal = readRole(workspaceRoot, name);
  roleCache.set(key, { at: now, refusal });
  return refusal;
}

/** A write refused because this node may not write the database. */
export class SharedWriteRefused extends Error {}

/** Whether a statement may write: everything but a read (SELECT, EXPLAIN,
 *  a PRAGMA without `=`, a WITH without a writing keyword) and the end of a
 *  transaction (COMMIT, ROLLBACK, END, RELEASE), which must always run. */
export function isWriteSql(sql: string): boolean {
  const text = sql.replace(/--[^\n]*\n?/g, " ").replace(/\/\*[\s\S]*?\*\//g, " ").trim().toLowerCase();
  const first = text.split(/[\s(;]+/, 1)[0] ?? "";
  if (first === "select" || first === "explain" || first === "values") return false;
  if (["commit", "rollback", "end", "release"].includes(first)) return false;
  if (first === "pragma") return text.includes("=");
  if (first === "with") return /\b(insert|update|delete|replace)\b/.test(text);
  return first !== "";
}

/** Make every writing statement of `db` ask `sharedWriteRefusal` before it
 *  runs (each run of a prepared statement, each `exec`). */
export function guardWrites(db: DatabaseSync, workspaceRoot: string, dbPath: string): DatabaseSync {
  const check = (): void => {
    const why = sharedWriteRefusal(workspaceRoot, dbPath);
    if (why !== null) throw new SharedWriteRefused(`${path.basename(dbPath)} is not written: ${why}`);
  };
  const prepare = db.prepare.bind(db);
  const exec = db.exec.bind(db);
  const guarded = db as unknown as { prepare: (sql: string) => unknown; exec: (sql: string) => void };
  guarded.prepare = (sql: string) => {
    const st = prepare(sql);
    if (!isWriteSql(sql)) return st;
    return new Proxy(st, {
      get(target, prop) {
        const v = Reflect.get(target, prop, target) as unknown;
        if (typeof v !== "function") return v;
        const f = v as (...a: unknown[]) => unknown;
        if (prop === "run" || prop === "get" || prop === "all" || prop === "iterate") {
          return (...a: unknown[]) => {
            check();
            return f.apply(target, a);
          };
        }
        return f.bind(target);
      },
    });
  };
  guarded.exec = (sql: string) => {
    if (isWriteSql(sql)) check();
    exec(sql);
  };
  return db;
}

/** Open a database, then check the gate of its workspace (review M1) and,
 *  ADR-049 S4, the node's role for a shared database; every later write
 *  checks the role again (fix round H4). */
export function openGatedDb(
  dbPath: string,
  onClosed: (why: string) => never = (why) => {
    process.stderr.write(`whatsapp: ${dbPath} is not written (${why}); exiting\n`);
    process.exit(STOPPED_BY_GATE);
  },
): DatabaseSync {
  const root = rootOfDb(dbPath);
  // The role first, before the open can create the file.
  const role = root === null ? null : sharedWriteRefusal(root, dbPath, Date.now(), true);
  if (role !== null) onClosed(role);
  const db = new DatabaseSync(dbPath);
  const why = root === null ? null : gateClosed(root);
  if (why !== null) {
    db.close();
    onClosed(why);
  }
  // Fix round of S10, L7 (as `core/src/db.rs`): the write-ahead log is set
  // only here, after the role check let this node write the file; a node
  // that may not write never puts a replica back in WAL mode (the receiver
  // refuses an install of a file in that mode).
  db.exec(`PRAGMA journal_mode = WAL;`);
  return root === null ? db : guardWrites(db, root, dbPath);
}
