// A session start command longer than tmux's message limit is run from a
// private file (2026-12-05: "command too long" stopped every DM session).
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, statSync } from "node:fs";
import { execFileSync } from "node:child_process";
import os from "node:os";
import path from "node:path";
import { LAUNCH_FILE_THRESHOLD, viaLaunchFile } from "./claude_session.js";

const head = ["new-window", "-t", "s", "-n", "w", "-P", "-F", "#{window_id}"];

test("launch file: a short command is passed unchanged", () => {
  const root = mkdtempSync(path.join(os.tmpdir(), "launch-"));
  const args = [...head, "cd '/x' && claude --a b"];
  assert.deepEqual(viaLaunchFile(args, root, "abc"), args);
});

test("launch file: a long command is written to a private file and run from it", () => {
  const root = mkdtempSync(path.join(os.tmpdir(), "launch-"));
  const out = path.join(root, "out.txt");
  const filler = "x".repeat(LAUNCH_FILE_THRESHOLD * 3);
  const inner = `printf '%s' 'it is a '"'"'test'"'"' ${filler}' > '${out}'`;
  const got = viaLaunchFile([...head, inner], root, "id/with:odd chars");
  assert.deepEqual(got.slice(0, -1), head);
  const m = /^exec sh '(.+)'$/.exec(got[got.length - 1]);
  assert.ok(m, got[got.length - 1]);
  const file = m![1];
  assert.equal(path.dirname(file), path.join(root, "memory", "session-launch"));
  assert.equal(path.basename(file), "id_with_odd_chars.sh");
  assert.equal(readFileSync(file, "utf8"), `${inner}\n`);
  assert.equal(statSync(file).mode & 0o777, 0o600);
  execFileSync("sh", ["-c", got[got.length - 1]]);
  assert.equal(readFileSync(out, "utf8"), `it is a 'test' ${filler}`);
});
