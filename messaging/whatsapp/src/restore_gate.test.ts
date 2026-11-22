import { test } from "node:test";
import { spawnSync } from "node:child_process";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { gateClosed, GATE_PATH, openGatedDb, rootOfDb, swarmRefusal, SWARM_DIR } from "./restore_gate.js";

test("the gate is open without the file, closed with it, closed when unreadable", () => {
  const ws = fs.mkdtempSync(path.join(os.tmpdir(), "wa-gate-"));
  fs.mkdirSync(path.join(ws, "memory"));
  assert.equal(gateClosed(ws), null);
  fs.writeFileSync(
    path.join(ws, GATE_PATH),
    JSON.stringify({ txn: "restore-x", since: "2026-11-11T00:00:00Z", reason: "restore" }),
  );
  assert.match(gateClosed(ws) ?? "", /restore-x/);
  fs.writeFileSync(path.join(ws, GATE_PATH), "{not json");
  assert.match(gateClosed(ws) ?? "", /cannot be parsed/);
  fs.rmSync(ws, { recursive: true, force: true });
});

test("obsolete deployment files refuse by name even when corrupt or dangling", () => {
  for (const name of ["memory/move-fence.json", "memory/control-plane-elsewhere.json"]) {
    const ws = fs.mkdtempSync(path.join(os.tmpdir(), "wa-legacy-"));
    fs.mkdirSync(path.join(ws, "memory"));
    const file = path.join(ws, name);
    fs.writeFileSync(file, "{broken");
    assert.match(gateClosed(ws) ?? "", /LegacyMoveState/);
    assert.ok(gateClosed(ws)?.includes(file));
    fs.unlinkSync(file);
    fs.symlinkSync(path.join(ws, "absent"), file);
    assert.match(gateClosed(ws) ?? "", /LegacyMoveState/);
    fs.rmSync(ws, {recursive:true,force:true});
  }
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
  fs.writeFileSync(path.join(ws, GATE_PATH), JSON.stringify({ txn: "restore-x" }));
  let refused = "";
  assert.throws(() =>
    openGatedDb(db, (why) => {
      refused = why;
      throw new Error("stopped");
    }),
  );
  assert.match(refused, /restore-x/);
  // A database outside a memory/ folder (tests, scratch) is not gated.
  openGatedDb(path.join(ws, "scratch.db")).close();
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

// ADR-049 S4 fix round H4: every write checks the role file, at most
// ROLE_STALE_MS old.
test("every write to a shared database checks the role, with a bound of one second", async () => {
  const { sharedWriteRefusal, isWriteSql, WRITES_FILE, ROLE_STALE_MS, SharedWriteRefused } = await import("./restore_gate.js");
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "h4-"));
  fs.mkdirSync(path.join(root, SWARM_DIR), { recursive: true });
  // The Rust side records the write mark (fix round of S4b, F5).
  const bin = path.join(root, "target/debug/nucleus");
  fs.mkdirSync(path.dirname(bin), { recursive: true });
  fs.writeFileSync(bin, `#!/bin/sh\necho "$*" >> '${path.join(root, "mark.log")}'\nexit 0\n`, { mode: 0o755 });
  const marks = () => (fs.existsSync(path.join(root, "mark.log")) ? fs.readFileSync(path.join(root, "mark.log"), "utf8").trim().split("\n").filter(Boolean) : []);
  const role = (writable: boolean, epoch: number) =>
    fs.writeFileSync(path.join(root, WRITES_FILE), JSON.stringify({ epoch, writable, primary: writable ? "node-a" : "node-b", term: epoch, returning: false, shared: ["whatsapp.db"] }));
  role(true, 1);
  const dbPath = path.join(root, "memory/whatsapp.db");
  const db = openGatedDb(dbPath);
  db.exec("CREATE TABLE t (x INTEGER)");
  const insert = db.prepare("INSERT INTO t VALUES (?)");
  const count = db.prepare("SELECT COUNT(*) AS n FROM t");
  insert.run(1);
  insert.run(11);
  assert.deepEqual(marks(), ["swarm mark"], "the mark of term 1 is recorded once, before the first write");
  // The node becomes a worker: within ROLE_STALE_MS every write is refused.
  role(false, 2);
  await new Promise((r) => setTimeout(r, ROLE_STALE_MS + 50));
  assert.throws(() => insert.run(2), SharedWriteRefused);
  assert.throws(() => db.exec("INSERT INTO t VALUES (3)"), SharedWriteRefused);
  assert.equal((count.get() as { n: number }).n, 2, "reads go on");
  // A per-machine database is not asked.
  assert.equal(sharedWriteRefusal(root, path.join(root, "memory/usage.db")), null);
  // A role file that cannot be read refuses.
  fs.writeFileSync(path.join(root, WRITES_FILE), "{");
  assert.match(sharedWriteRefusal(root, dbPath, Date.now() + 10 * ROLE_STALE_MS) ?? "", /cannot be parsed/);
  // Primary again, in term 3: its mark is recorded.
  role(true, 3);
  assert.equal(sharedWriteRefusal(root, dbPath, Date.now() + 20 * ROLE_STALE_MS), null);
  assert.deepEqual(marks(), ["swarm mark", "swarm mark"]);
  // A mark that cannot be recorded refuses the write.
  fs.writeFileSync(bin, "#!/bin/sh\necho 'this node is a worker' >&2\nexit 75\n", { mode: 0o755 });
  role(true, 4);
  assert.match(sharedWriteRefusal(root, dbPath, Date.now() + 30 * ROLE_STALE_MS) ?? "", /write mark could not be recorded/);
  for (const [sql, w] of [
    ["SELECT 1", false],
    ["  -- c\n select x from t", false],
    ["PRAGMA journal_mode", false],
    ["PRAGMA journal_mode = WAL", true],
    ["WITH a AS (SELECT 1) SELECT * FROM a", false],
    ["WITH a AS (SELECT 1) INSERT INTO t SELECT * FROM a", true],
    ["INSERT INTO t VALUES (1)", true],
    ["BEGIN IMMEDIATE", true],
    ["COMMIT", false],
    ["ROLLBACK", false],
  ] as const) {
    assert.equal(isWriteSql(sql), w, sql);
  }
  db.close();
  fs.rmSync(root, { recursive: true, force: true });
});

test("F6 F8 both obsolete roles refuse start; an unset role retains the old behavior", () => {
  const ws=fs.mkdtempSync(path.join(os.tmpdir(),"wa-role-"));
  try {
    for (const role of ["control","node", ""]) {
      fs.writeFileSync(path.join(ws,".env"),`NUCLEUS_MACHINE_ROLE=${role}\n`);
      assert.match(gateClosed(ws) ?? "",/LegacyMachineRole.*NUCLEUS_MACHINE_ROLE is no longer used/);
    }
    fs.writeFileSync(path.join(ws,".env"),"");
    assert.equal(gateClosed(ws),null);
  } finally {fs.rmSync(ws,{recursive:true,force:true});}
});

test("F6 F8 an obsolete process environment is refused even without a workspace setting",()=>{
  const ws=fs.mkdtempSync(path.join(os.tmpdir(),"wa-env-role-"));
  try {
    for (const role of ["control","node",""]) {
      const child=spawnSync(process.execPath,["--import","tsx","--input-type=module","-e",
        `import {gateClosed} from './src/restore_gate.ts'; console.log(gateClosed(${JSON.stringify(ws)}));`],
        {cwd:new URL("..",import.meta.url),env:{...process.env,NUCLEUS_MACHINE_ROLE:role},encoding:"utf8",timeout:10000});
      assert.equal(child.status,0,child.stderr);
      assert.match(child.stdout,/LegacyMachineRole.*NUCLEUS_MACHINE_ROLE is no longer used/);
    }
  } finally {fs.rmSync(ws,{recursive:true,force:true});}
});
