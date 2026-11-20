import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { BEATS_DIR, WhatsAppBeat, writeBeat } from "./swarm_beat.js";

test("the WhatsApp beat is written only when the swarm folder exists", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "beat-"));
  try {
    assert.equal(writeBeat(root, 1000), false);
    assert.equal(fs.existsSync(path.join(root, "memory")), false, "[swarm] off: nothing written");
    fs.mkdirSync(path.join(root, BEATS_DIR), { recursive: true });
    const beat = new WhatsAppBeat(root, 60_000, () => 4242);
    beat.up();
    assert.equal(fs.readFileSync(path.join(root, BEATS_DIR, "whatsapp"), "utf8"), "4242");
    assert.equal(beat.running, true);
    beat.down();
    assert.equal(beat.running, false);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});
