import { test } from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { isToolFailure, migratePrivateCopy } from "./migrate_copy.js";

test("the schema-only module uses the owners on a private copy and never opens a live database", { timeout: 5000 }, () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "schema-copy-"));
  try {
    const dir = path.join(root, "memory/swarm/return-base/schema"); fs.mkdirSync(dir, { recursive: true });
    const file = path.join(dir, "base-whatsapp.db");
    const old = new DatabaseSync(file);
    old.exec("CREATE TABLE seen_messages(chat_id TEXT NOT NULL,wa_msg_id TEXT NOT NULL,seen_at TEXT NOT NULL,PRIMARY KEY(chat_id,wa_msg_id)); INSERT INTO seen_messages VALUES('fixture','message','now')"); old.close();
    const fetch = globalThis.fetch;
    globalThis.fetch = () => { throw new Error("migration must not contact a service"); };
    try { migratePrivateCopy("whatsapp.db", file); migratePrivateCopy("whatsapp.db", file); }
    finally { globalThis.fetch = fetch; }
    const migrated = new DatabaseSync(file);
    const columns = migrated.prepare("SELECT name FROM pragma_table_info('seen_messages')").all().map((r) => r.name);
    assert.ok(columns.includes("status"));
    assert.equal(migrated.prepare("SELECT COUNT(*) AS n FROM seen_messages").get()?.n, 1); migrated.close();
    assert.throws(() => migratePrivateCopy("whatsapp.db", path.join(root, "memory/whatsapp.db")), /private copy/);
    assert.equal(fs.existsSync(path.join(root, "memory/whatsapp.db")), false);
    assert.throws(() => migratePrivateCopy("other.db", path.join(dir, "other.db")), /no WhatsApp owning schema/);
  } finally { fs.rmSync(root, { recursive: true, force: true }); }
});

test("a native module that does not load is the tool's failure, a migration error is not (review M3)", () => {
  assert.equal(isToolFailure(Object.assign(new Error("dlopen failed"), { code: "ERR_DLOPEN_FAILED" })), true);
  assert.equal(isToolFailure(new Error("was compiled against a different Node.js version using NODE_MODULE_VERSION 115")), true);
  assert.equal(isToolFailure(new Error("Could not locate the bindings file")), true);
  assert.equal(isToolFailure(new Error("SqliteError: no such column: status")), false);
  assert.equal(isToolFailure(new Error("schema-only migration requires a private copy in the return folder")), false);
});
