import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { gateClosed, GATE_PATH } from "./restore_gate.js";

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
