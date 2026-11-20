import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { gateClosed, GATE_PATH, FENCE_PATH, ELSEWHERE_PATH, openGatedDb, rootOfDb, swarmRefusal, SWARM_DIR } from "./restore_gate.js";

test("the gate is open without the file, closed with it, closed when unreadable", () => {
  const ws = fs.mkdtempSync(path.join(os.tmpdir(), "wa-gate-"));
  fs.mkdirSync(path.join(ws, "memory"));
  assert.equal(gateClosed(ws), null);
  fs.writeFileSync(
    path.join(ws, GATE_PATH),
    JSON.stringify({ txn: "move-out-x", since: "2026-11-11T00:00:00Z", reason: "moved" }),
  );
  assert.match(gateClosed(ws) ?? "", /move-out-x/);
  fs.writeFileSync(path.join(ws, GATE_PATH), "{not json");
  assert.match(gateClosed(ws) ?? "", /cannot be parsed/);
  fs.rmSync(ws, { recursive: true, force: true });
});

test("the move fence counts as a closed gate (ADR-047 review H1)", () => {
  const ws = fs.mkdtempSync(path.join(os.tmpdir(), "wa-gate-"));
  fs.mkdirSync(path.join(ws, "memory"));
  fs.writeFileSync(
    path.join(ws, FENCE_PATH),
    JSON.stringify({ move_id: "m1", direction: "out", since: "2026-11-11T00:00:00Z", reason: "moved" }),
  );
  assert.match(gateClosed(ws) ?? "", /move-out-m1/);
  fs.writeFileSync(path.join(ws, FENCE_PATH), "{");
  assert.match(gateClosed(ws) ?? "", /cannot be parsed/);
  fs.rmSync(ws, { recursive: true, force: true });
});

test("a database under memory/ is opened only while the gate is open (review M1)", () => {
  const ws = fs.mkdtempSync(path.join(os.tmpdir(), "wa-gate-"));
  fs.mkdirSync(path.join(ws, "memory"));
  const db = path.join(ws, "memory", "whatsapp.db");
  assert.equal(rootOfDb(db), ws);
  assert.equal(rootOfDb(path.join(ws, "x.db")), null);
  const open = openGatedDb(db);
  open.exec("CREATE TABLE t (x)");
  open.close();
  fs.writeFileSync(path.join(ws, FENCE_PATH), JSON.stringify({ move_id: "m1", direction: "out" }));
  let refused = "";
  assert.throws(() =>
    openGatedDb(db, (why) => {
      refused = why;
      throw new Error("stopped");
    }),
  );
  assert.match(refused, /move-out-m1/);
  // A database outside a memory/ folder (tests, scratch) is not gated.
  openGatedDb(path.join(ws, "scratch.db")).close();
  fs.rmSync(ws, { recursive: true, force: true });
});

test("a retired control plane counts as a closed gate (ADR-047 review N-M4)", () => {
  const ws = fs.mkdtempSync(path.join(os.tmpdir(), "wa-gate-"));
  fs.mkdirSync(path.join(ws, "memory"));
  fs.writeFileSync(path.join(ws, ELSEWHERE_PATH), JSON.stringify({ move_id: "m1", peer: "homelab", since: "x" }));
  assert.match(gateClosed(ws) ?? "", /runs on homelab/);
  let refused = "";
  assert.throws(() =>
    openGatedDb(path.join(ws, "memory", "whatsapp.db"), (why) => {
      refused = why;
      throw new Error("stopped");
    }),
  );
  assert.match(refused, /runs on homelab/);
  fs.writeFileSync(path.join(ws, ELSEWHERE_PATH), "{");
  assert.match(gateClosed(ws) ?? "", /cannot be parsed/);
  fs.rmSync(ws, { recursive: true, force: true });
});

// ADR-049 S4: the role of a shared database, decided by the Rust binary.
test("a shared database is refused on a worker and opened as before without the swarm folder", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "s4-"));
  fs.mkdirSync(path.join(root, "memory"));
  const db = path.join(root, "memory/whatsapp.db");
  // No swarm folder: nothing is asked; the database opens as before.
  assert.equal(swarmRefusal(root, db), null);
  openGatedDb(db).close();
  // The folder exists and no binary is built: refused (fail closed).
  fs.mkdirSync(path.join(root, SWARM_DIR), { recursive: true });
  assert.match(swarmRefusal(root, db) ?? "", /no nucleus binary/);
  // A binary that answers 75 (a worker) and one that answers 0.
  const bin = path.join(root, "target/debug/nucleus");
  fs.mkdirSync(path.dirname(bin), { recursive: true });
  fs.writeFileSync(bin, "#!/bin/sh\necho 'this node is a worker; the primary is node-b' >&2\nexit 75\n", { mode: 0o755 });
  assert.match(swarmRefusal(root, db) ?? "", /the primary is node-b/);
  let refused = "";
  assert.throws(() =>
    openGatedDb(db, (why) => {
      refused = why;
      throw new Error("closed");
    }),
  );
  assert.match(refused, /node-b/);
  fs.writeFileSync(bin, "#!/bin/sh\nexit 0\n", { mode: 0o755 });
  assert.equal(swarmRefusal(root, db), null);
  openGatedDb(db).close();
  fs.rmSync(root, { recursive: true, force: true });
});
