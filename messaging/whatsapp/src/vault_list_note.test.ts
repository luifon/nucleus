// The test table shared with core/src/vault/list_note.rs: both copies of the
// list-note rule must give the same answers. Add cases in
// core/testdata/list_note_vectors.json.
import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { isListNoteOf, leafFor, listNoteName } from "./vault_list_note.js";

interface Vectors {
  is_list_note_of: { folder: string; file: string; expected: boolean }[];
  list_note_name: { folder: string; expected: string }[];
  leaf_for: { folder: string; files: string[]; leaf: string; moving?: string; expected?: string; refused?: boolean }[];
}

const vectors: Vectors = JSON.parse(
  fs.readFileSync(
    path.join(path.dirname(fileURLToPath(import.meta.url)), "../../../core/testdata/list_note_vectors.json"),
    "utf-8",
  ),
);

test("the shared table of list note names", () => {
  for (const c of vectors.is_list_note_of) {
    assert.equal(isListNoteOf(c.folder, c.file), c.expected, `${JSON.stringify(c.folder)} ${JSON.stringify(c.file)}`);
  }
  for (const c of vectors.list_note_name) {
    const name = listNoteName(c.folder);
    assert.equal(name, c.expected, c.folder);
    assert.ok(isListNoteOf(c.folder, name), `a new name is a list note of its folder: ${name}`);
  }
});

test("the shared table of writer targets", () => {
  for (const c of vectors.leaf_for) {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "list-note-"));
    const dir = path.join(tmp, c.folder);
    fs.mkdirSync(dir);
    for (const f of c.files) fs.writeFileSync(path.join(dir, f), "x");
    const got = leafFor(dir, c.leaf, c.moving);
    if (c.refused) {
      assert.ok("refused" in got && got.refused.includes("more than one list note"), `${JSON.stringify(c)}: ${JSON.stringify(got)}`);
    } else {
      assert.deepEqual(got, { leaf: c.expected }, JSON.stringify(c));
    }
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
