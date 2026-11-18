// A stop by SIGTERM is a normal end (stop.ts): the bot's process tree, run
// as the service manager runs it (tsx, the whole process group signalled),
// exits 0. Without the handler it does not.

import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const TSX = path.join(import.meta.dirname, "..", "node_modules", ".bin", "tsx");
const STOP = path.join(import.meta.dirname, "stop.ts");

/** Run `body` under tsx in its own process group, SIGTERM the group once
 *  it is ready, and return its exit code and signal. */
async function stopGroup(body: string): Promise<{ code: number | null; signal: NodeJS.Signals | null; marker: boolean }> {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "nucleus-stop-"));
  const marker = path.join(dir, "cleaned");
  const script = path.join(dir, "bot.ts");
  fs.writeFileSync(script, body.replaceAll("__STOP__", JSON.stringify(STOP)).replaceAll("__MARKER__", JSON.stringify(marker)));
  const child = spawn(TSX, [script], { detached: true, stdio: ["ignore", "pipe", "inherit"] });
  await new Promise<void>((resolve) => child.stdout!.on("data", (d) => String(d).includes("ready") && resolve()));
  process.kill(-child.pid!, "SIGTERM");
  const [code, signal] = await new Promise<[number | null, NodeJS.Signals | null]>((resolve) =>
    child.on("exit", (c, s) => resolve([c, s])),
  );
  return { code, signal, marker: fs.existsSync(marker) };
}

test("a SIGTERM to the bot's process group ends it with exit 0 after its cleanup", async () => {
  const r = await stopGroup(`
    import fs from "node:fs";
    import { exitCleanlyOnStop } from __STOP__;
    exitCleanlyOnStop(() => fs.writeFileSync(__MARKER__, "x"), { info() {}, warn() {} });
    setInterval(() => {}, 1000);
    console.log("ready");
  `);
  assert.deepEqual(r, { code: 0, signal: null, marker: true });
});

test("without the handler the same stop is not a clean exit", async () => {
  const r = await stopGroup(`
    setInterval(() => {}, 1000);
    console.log("ready");
  `);
  assert.ok(r.code !== 0, JSON.stringify(r));
});
