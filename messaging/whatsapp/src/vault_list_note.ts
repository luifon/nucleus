/**
 * A folder's list note: the note that lists or explains the other notes of
 * its folder.
 *
 * The vault's naming rule of 2026-12-10 (CLAUDE.md Rule 9): a list note is
 * named `<folder words> index.md` (`Inbox index.md`, `Nucleus index.md`),
 * because many notes named `README.md` or `index.md` cannot be told apart in
 * Obsidian. Older list notes keep the names `README.md` and `index.md` until
 * they are renamed, so every reader accepts all three forms. A note that
 * Nucleus writes is never named `README.md` or `index.md`.
 *
 * Same rules as `core/src/vault/list_note.rs`; change both together.
 */
import fs from "node:fs";
import path from "node:path";

/** True for `README.md`, `index.md` or a name that ends in ` index.md`, in any letter case. */
export function isListNote(fileName: string): boolean {
  const lower = fileName.toLowerCase();
  if (!lower.endsWith(".md")) return false;
  const stem = lower.slice(0, -3);
  return stem === "readme" || stem === "index" || (stem.endsWith(" index") && stem.trim() !== "index");
}

function isOldName(fileName: string): boolean {
  const lower = fileName.toLowerCase();
  return lower === "readme.md" || lower === "index.md";
}

/**
 * The words of a folder name: a leading PARA number (`0-` to `9-`) is
 * removed and hyphens become spaces (`0-Inbox` → `Inbox`, `Side-Work` →
 * `Side Work`).
 */
export function folderWords(folderName: string): string {
  const rest = /^[0-9]-./.test(folderName) ? folderName.slice(2) : folderName;
  return rest.replace(/-/g, " ").trim();
}

/** The name of a new list note of the folder `folderName`: `<folder words> index.md`. */
export function listNoteName(folderName: string): string {
  const words = folderWords(folderName);
  return words ? `${words} index.md` : "index.md";
}

/**
 * The list note directly in `dir`, if it has one. With more than one, the
 * order is: `<folder words> index.md`, another `* index.md`, `index.md`,
 * `README.md`; names of one rank by name.
 */
export function existingListNote(dir: string, except?: string): string | null {
  let entries: fs.Dirent[];
  try {
    entries = fs.readdirSync(dir, { withFileTypes: true });
  } catch {
    return null;
  }
  const own = listNoteName(path.basename(dir)).toLowerCase();
  const rank = (name: string): number => {
    const lower = name.toLowerCase();
    if (lower === own) return 0;
    if (!isOldName(name)) return 1;
    return lower === "index.md" ? 2 : 3;
  };
  const found = entries
    .filter((e) => e.isFile() && isListNote(e.name) && e.name !== except)
    .map((e) => e.name)
    .sort((a, b) => rank(a) - rank(b) || (a < b ? -1 : a > b ? 1 : 0));
  return found[0] ?? null;
}

/**
 * The file name a writer uses for a note it was asked to write as `leaf` in
 * the folder `dir`. A name that is not a list-note name is returned
 * unchanged. For a list-note name: the folder's existing list note under any
 * of its names (so a folder never gets a second one), else
 * `<folder words> index.md` for the old names `README.md` and `index.md`,
 * else `leaf` itself (it already has the new form).
 *
 * `moving` names a file of `dir` that is being renamed (a move inside the
 * folder): it does not count as the folder's existing list note, so a
 * `README.md` can be renamed to `<folder words> index.md`.
 */
export function leafFor(dir: string, leaf: string, moving?: string): string {
  if (!isListNote(leaf)) return leaf;
  const existing = existingListNote(dir, moving);
  if (existing) return existing;
  if (isOldName(leaf)) return listNoteName(path.basename(dir));
  return leaf;
}
