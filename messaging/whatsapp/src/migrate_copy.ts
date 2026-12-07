// S10: the real owners' schema work, on a private reconciliation snapshot.
// This module imports no socket or bot entry point and starts no session.
import path from "node:path";
import { fileURLToPath } from "node:url";
import { ChatSessionStore } from "./db.js";
import { WorkStore } from "./operator_dm.js";
import { JobStore } from "./jobs.js";
import { DocStore } from "./docstore.js";

export function migratePrivateCopy(name: string, filename: string): void {
  const file = path.resolve(filename);
  const required = `${path.sep}memory${path.sep}swarm${path.sep}return-base${path.sep}schema${path.sep}`;
  if (!file.includes(required)) throw new Error("schema-only migration requires a private copy in the return folder");
  if (name === "whatsapp.db") {
    const chat = new ChatSessionStore(file);
    try { const work = new WorkStore(file); work.close(); }
    finally { chat.close(); }
  } else if (name === "jobs.db") {
    const jobs = new JobStore({ dbPath: file }); jobs.close();
  } else if (name === "documents.db") {
    const docs = new DocStore({ dbPath: file, documentsDir: path.join(path.dirname(file), ".migration-documents") });
    docs.close();
  } else throw new Error("no WhatsApp owning schema for this database");
}

/** A failure of the runtime or a native module, not of a migration. */
export function isToolFailure(error: unknown): boolean {
  const code = typeof error === "object" && error !== null && "code" in error ? String((error as { code: unknown }).code) : "";
  return /ERR_DLOPEN_FAILED|ERR_MODULE_NOT_FOUND|MODULE_NOT_FOUND/.test(code) || /NODE_MODULE_VERSION|bindings file|was compiled against a different Node\.js version/.test(String(error));
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    if (process.argv.length !== 4) throw new Error("schema-only migration expects database and private-copy path");
    migratePrivateCopy(process.argv[2], process.argv[3]);
  } catch (error) {
    console.error(String(error));
    // Review M3: status 3 is a failed migration (the Rust side then makes
    // the base uncertain). A native module that does not load (an ABI
    // mismatch after a Node.js upgrade, a missing build) is the tool's
    // failure: status 4, as is anything that ends before this handler.
    process.exitCode = isToolFailure(error) ? 4 : 3;
  }
}
