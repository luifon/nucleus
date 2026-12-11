/**
 * A folder's list note: the note that lists or explains the other notes of
 * its folder.
 *
 * The vault's naming rule of 2026-12-10 (CLAUDE.md Rule 9): a list note is
 * named after its folder and ends in `index` (`Inbox index.md`,
 * `Nucleus index.md`), because many notes named `README.md` or `index.md`
 * cannot be told apart in Obsidian. Older list notes keep the names
 * `README.md` and `index.md` until they are renamed.
 *
 * A note is the list note OF A FOLDER when its name is `README.md` or
 * `index.md` (any letter case), or when the last word of its name is
 * `index` and every word of the folder's name occurs in the rest of the
 * note's name as a whole word, in any order. `Stock index.md` in the folder
 * `Needs-me` is an ordinary note.
 *
 * Words are compared after: lower case, accents removed (NFD, combining
 * marks dropped), and splitting at every character that is not a letter or
 * digit. A leading PARA number of a top folder (`0-` to `9-`) is not a word
 * of the folder.
 *
 * Same rules as `core/src/vault/list_note.rs`; both run the test table
 * `core/testdata/list_note_vectors.json`. Change both together.
 */
import fs from "node:fs";
import path from "node:path";

/** The words of `text`: lower case, accents removed, split at every character that is not a letter or digit. */
export function words(text: string): string[] {
  const folded = text.toLowerCase().normalize("NFD").replace(/\p{M}/gu, "");
  // Rust's char::is_alphanumeric is Alphabetic or a numeric general category.
  return folded.match(/[\p{Alphabetic}\p{N}]+/gu) ?? [];
}

function withoutParaNumber(folderName: string): string {
  return /^[0-9]-./.test(folderName) ? folderName.slice(2) : folderName;
}

/** The words of a folder name, without a leading PARA number. */
export function folderWords(folderName: string): string[] {
  return words(withoutParaNumber(folderName));
}

function mdStem(fileName: string): string | null {
  return fileName.length >= 3 && asciiLower(fileName.slice(-3)) === ".md" ? fileName.slice(0, -3) : null;
}

/** True for the two old names, `README.md` and `index.md` (any letter case). */
export function isOldName(fileName: string): boolean {
  const stem = mdStem(fileName);
  return stem !== null && (asciiLower(stem) === "readme" || asciiLower(stem) === "index");
}

/** Lower case of ASCII letters only, as Rust's eq_ignore_ascii_case compares. */
function asciiLower(s: string): string {
  return s.replace(/[A-Z]/g, (c) => c.toLowerCase());
}

/** True when `fileName` is the list note of the folder named `folderName`. */
export function isListNoteOf(folderName: string, fileName: string): boolean {
  const stem = mdStem(fileName);
  if (stem === null) return false;
  if (isOldName(fileName)) return true;
  const note = words(stem);
  if (note.pop() !== "index") return false;
  const folder = folderWords(folderName);
  return folder.length > 0 && folder.every((w) => note.includes(w));
}

/**
 * The name of a new list note of the folder `folderName`: the folder name
 * without a leading PARA number, hyphens as spaces, then ` index.md`.
 */
export function listNoteName(folderName: string): string {
  const w = withoutParaNumber(folderName).replace(/-/g, " ").trim();
  return w ? `${w} index.md` : "index.md";
}

/** The list notes directly in `dir`, by name, without `except`. */
export function listNotesIn(dir: string, except?: string): string[] {
  let entries: fs.Dirent[];
  try {
    entries = fs.readdirSync(dir, { withFileTypes: true });
  } catch {
    return [];
  }
  const folder = path.basename(dir);
  return entries
    .filter((e) => e.isFile() && e.name !== except && isListNoteOf(folder, e.name))
    .map((e) => e.name)
    .sort(byCodePoint);
}

function byCodePoint(a: string, b: string): number {
  const x = Array.from(a);
  const y = Array.from(b);
  for (let i = 0; i < Math.min(x.length, y.length); i++) {
    const d = x[i].codePointAt(0)! - y[i].codePointAt(0)!;
    if (d !== 0) return d;
  }
  return x.length - y.length;
}

/**
 * The file name a writer uses when it is asked to write `leaf` into the
 * folder `dir`. `moving` names a file of `dir` that is being renamed to
 * `leaf`; it does not count as an existing file of the folder.
 *
 * - A file of the folder with this exact name receives the text.
 * - Any other name that is not a list-note name of this folder is used as it is.
 * - A list-note name: the folder's one list note under any of its names
 *   (a list note named in another letter case counts as named). None:
 *   `<folder words> index.md` for `README.md` / `index.md`, the name itself
 *   otherwise. More than one: `refused` with the reason; nothing may be
 *   written.
 */
export function leafFor(dir: string, leaf: string, moving?: string): { leaf: string } | { refused: string } {
  if (leaf !== moving && listed(dir, leaf)) return { leaf };
  const folder = path.basename(dir);
  if (!isListNoteOf(folder, leaf)) return { leaf };
  const found = listNotesIn(dir, moving);
  const same = found.find((n) => n.toLowerCase() === leaf.toLowerCase());
  if (same) return { leaf: same };
  if (found.length === 0) return { leaf: isOldName(leaf) ? listNoteName(folder) : leaf };
  if (found.length === 1) return { leaf: found[0] };
  return {
    refused: `the folder ${folder} has more than one list note (${found.join(", ")}); nothing was written. Keep one of them`,
  };
}

/** True when the folder holds a regular file with exactly the name `leaf`. */
function listed(dir: string, leaf: string): boolean {
  try {
    return fs.readdirSync(dir, { withFileTypes: true }).some((e) => e.isFile() && e.name === leaf);
  } catch {
    return false;
  }
}
