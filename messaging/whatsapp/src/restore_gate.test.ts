import { test } from "node:test";
import { spawnSync } from "node:child_process";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { gateClosed, GATE_PATH, openGatedDb, rootOfDb } from "./restore_gate.js";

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
