import { test } from "node:test";
import { spawnSync } from "node:child_process";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { legacyStateRefusal, openCheckedDb, rootOfDb } from "./legacy_state.js";

test("obsolete deployment files refuse by name even when corrupt or dangling", () => {
  for (const name of ["memory/move-fence.json", "memory/control-plane-elsewhere.json"]) {
    const ws = fs.mkdtempSync(path.join(os.tmpdir(), "wa-legacy-"));
    fs.mkdirSync(path.join(ws, "memory"));
    assert.equal(legacyStateRefusal(ws), null);
    const file = path.join(ws, name);
    fs.writeFileSync(file, "{broken");
    assert.match(legacyStateRefusal(ws) ?? "", /LegacyMoveState/);
    assert.ok(legacyStateRefusal(ws)?.includes(file));
    fs.unlinkSync(file);
    fs.symlinkSync(path.join(ws, "absent"), file);
    assert.match(legacyStateRefusal(ws) ?? "", /LegacyMoveState/);
    fs.rmSync(ws, {recursive:true,force:true});
  }
});

test("a database under memory/ is opened only without old deployment state", () => {
  const ws = fs.mkdtempSync(path.join(os.tmpdir(), "wa-legacy-db-"));
  fs.mkdirSync(path.join(ws, "memory"));
  const db = path.join(ws, "memory", "whatsapp.db");
  assert.equal(rootOfDb(db), ws);
  assert.equal(rootOfDb(path.join(ws, "x.db")), null);
  const open = openCheckedDb(db);
  open.exec("CREATE TABLE t (x)");
  open.close();
  // The restore gate file of the removed update generations is not read.
  fs.writeFileSync(path.join(ws, "memory/restore-in-progress.json"), JSON.stringify({ txn: "restore-x" }));
  openCheckedDb(db).close();
  fs.writeFileSync(path.join(ws, "memory/move-fence.json"), "{}");
  let refused = "";
  assert.throws(() =>
    openCheckedDb(db, (why) => {
      refused = why;
      throw new Error("stopped");
    }),
  );
  assert.match(refused, /LegacyMoveState/);
  // A database outside a memory/ folder (tests, scratch) is not checked.
  openCheckedDb(path.join(ws, "scratch.db")).close();
  fs.rmSync(ws, { recursive: true, force: true });
});

// ADR-049 S4: the role of a shared database, decided by the Rust binary.
test("F6 F8 both obsolete roles refuse start; an unset role retains the old behavior", () => {
  const ws=fs.mkdtempSync(path.join(os.tmpdir(),"wa-role-"));
  try {
    for (const role of ["control","node", ""]) {
      fs.writeFileSync(path.join(ws,".env"),`NUCLEUS_MACHINE_ROLE=${role}\n`);
      assert.match(legacyStateRefusal(ws) ?? "",/LegacyMachineRole.*NUCLEUS_MACHINE_ROLE is no longer used/);
    }
    fs.writeFileSync(path.join(ws,".env"),"");
    assert.equal(legacyStateRefusal(ws),null);
  } finally {fs.rmSync(ws,{recursive:true,force:true});}
});

test("F6 F8 an obsolete process environment is refused even without a workspace setting",()=>{
  const ws=fs.mkdtempSync(path.join(os.tmpdir(),"wa-env-role-"));
  try {
    for (const role of ["control","node",""]) {
      const child=spawnSync(process.execPath,["--import","tsx","--input-type=module","-e",
        `import {legacyStateRefusal} from './src/legacy_state.ts'; console.log(legacyStateRefusal(${JSON.stringify(ws)}));`],
        {cwd:new URL("..",import.meta.url),env:{...process.env,NUCLEUS_MACHINE_ROLE:role},encoding:"utf8",timeout:10000});
      assert.equal(child.status,0,child.stderr);
      assert.match(child.stdout,/LegacyMachineRole.*NUCLEUS_MACHINE_ROLE is no longer used/);
    }
  } finally {fs.rmSync(ws,{recursive:true,force:true});}
});
