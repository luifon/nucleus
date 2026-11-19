import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { skillHookCommand, statusLineCommand, withNucleusSettings } from "./session_settings.js";

const here = path.dirname(fileURLToPath(import.meta.url));
const fixture = JSON.parse(readFileSync(path.join(here, "../../../core/testdata/session_settings.json"), "utf-8")) as {
  workspace: string;
  cases: { sandbox: unknown; expected: unknown }[];
};

test("session settings: the same value as the Rust builder (shared fixture)", () => {
  for (const c of fixture.cases) {
    assert.deepEqual(JSON.parse(withNucleusSettings(JSON.stringify(c.sandbox), fixture.workspace)), c.expected);
  }
});

test("session settings: a relative workspace adds nothing; paths are quoted for the shell", () => {
  assert.equal(withNucleusSettings('{"sandbox":{"enabled":false}}', "."), '{"sandbox":{"enabled":false}}');
  assert.equal(
    statusLineCommand("/w/it's here"),
    "cd '/w/it'\\''s here' && '/w/it'\\''s here/target/release/nucleus' usage limit-reading --workspace '/w/it'\\''s here'",
  );
  assert.equal(skillHookCommand("/w"), "python3 '/w/tools/stamp-skill-last-used.py' --workspace '/w'");
});
