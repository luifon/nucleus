import { test } from "node:test";
import assert from "node:assert/strict";
import { chmodSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { actionLabel, noteLines, nucleusActionStores, toolFailuresInJsonl, unmentionedFailures, withNotes } from "./checked_output.js";
import { DEFAULT_TEXTS, textsFrom } from "./texts.js";

const vectors = JSON.parse(
  readFileSync(path.join(import.meta.dirname, "../../../core/testdata/checked_output_vectors.json"), "utf8"),
) as { failures: Array<{ name: string; records: unknown[]; reply: string; failures: string[]; unmentioned: string[] }> };

test("the failure rule matches the shared ADR-044 vectors", () => {
  assert.ok(vectors.failures.length > 0);
  for (const c of vectors.failures) {
    const jsonl = c.records.map((r) => JSON.stringify(r) + "\n").join("");
    const got = toolFailuresInJsonl(jsonl);
    assert.deepEqual(got, c.failures, `failures, ${c.name}`);
    assert.deepEqual(unmentionedFailures(c.reply, got), c.unmentioned, `unmentioned, ${c.name}`);
  }
});

test("note lines: failures, unconfirmed and uncheckable statements, never confirmed ones", () => {
  const lines = noteLines(DEFAULT_TEXTS, ["Bash"], {
    findings: [
      { kind: "whatsapp_message", verdict: "confirmed" },
      { kind: "push", reference: "4", verdict: "not_found" },
      { kind: "discord_message", verdict: "not_checkable" },
    ],
  });
  assert.deepEqual(lines, [
    "⚠️ A step failed: Bash",
    "⚠️ Not found in the records: a push (item #4)",
    "ℹ️ Not checkable: a Discord message sent",
  ]);
  assert.equal(withNotes("Done.\n", lines.slice(0, 1)), "Done.\n\n⚠️ A step failed: Bash");
  assert.equal(withNotes("Done.", []), "Done.");
  assert.equal(actionLabel(DEFAULT_TEXTS.actionLabels, { kind: "task_started", reference: "ab12cd34", verdict: "not_found" }), "a task started (ab12cd34)");
});

test("the note texts and action labels can be overridden under [whatsapp.texts]", () => {
  const t = textsFrom({ step_failed: "⚠️ Falhou: {tool}", action_labels: { push: "um push", bogus: "x" } });
  assert.equal(t.stepFailed, "⚠️ Falhou: {tool}");
  assert.equal(t.actionLabels.push, "um push");
  assert.equal(t.actionLabels.draft_pr, DEFAULT_TEXTS.actionLabels.draft_pr);
  assert.ok(!("bogus" in t.actionLabels));
  assert.equal(DEFAULT_TEXTS.actionLabels.push, "a push", "the defaults are not changed");
});

test("without the nucleus binary the check reports an error and there is no list", async () => {
  const warned: string[] = [];
  const stores = nucleusActionStores(null, "/nonexistent", { warn: (_o, m) => warned.push(m) });
  assert.deepEqual(await stores.check("I sent it.", Date.now(), null), { error: "the nucleus binary is not built" });
  assert.equal(await stores.list(null), null);
});

/** A stand-in for the `nucleus` binary: waits `secs`, then prints `out`
 *  (written by the test into its own temporary directory). */
function fakeBin(secs: number, out: string): string {
  const dir = mkdtempSync(path.join(tmpdir(), "nucleus-actions-"));
  const bin = path.join(dir, "nucleus");
  writeFileSync(bin, `#!/bin/sh\ncat >/dev/null\nsleep ${secs}\nprintf '%s' '${out}'\n`);
  chmodSync(bin, 0o755);
  return bin;
}

// M10: the command runs as a child process; the event loop keeps running.
test("the action check runs without blocking the event loop, and is stopped at its time limit", async () => {
  const stores = nucleusActionStores(fakeBin(0.5, '{"findings":[{"kind":"push","verdict":"not_checkable"}]}'), tmpdir(), { warn() {} });
  let ticks = 0;
  const timer = setInterval(() => ticks++, 20);
  const r = await stores.check("I pushed it.", Date.now(), null);
  clearInterval(timer);
  assert.deepEqual(r, { findings: [{ kind: "push", verdict: "not_checkable" }] });
  assert.ok(ticks >= 10, `the event loop ran ${ticks} timer ticks while the check ran`);

  const warned: string[] = [];
  const slow = nucleusActionStores(fakeBin(5, "{}"), tmpdir(), { warn: (_o, m) => warned.push(m) }, 300);
  const started = Date.now();
  assert.deepEqual(await slow.check("I pushed it.", Date.now(), null), { error: "a store could not be read" });
  assert.ok(Date.now() - started < 3_000);
  assert.equal(await slow.list(null), null);
  assert.equal(warned.length, 2);
});
