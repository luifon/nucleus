import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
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

test("without the nucleus binary the check reports an error and there is no list", () => {
  const warned: string[] = [];
  const stores = nucleusActionStores(null, "/nonexistent", { warn: (_o, m) => warned.push(m) });
  assert.deepEqual(stores.check("I sent it.", Date.now(), null), { error: "the nucleus binary is not built" });
  assert.equal(stores.list(null), null);
});
