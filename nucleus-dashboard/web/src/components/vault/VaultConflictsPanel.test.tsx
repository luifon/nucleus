// The vault conflicts tab (ADR-047 §5) and its "what needs you" link
// `/vault?conflict=N` (ADR-046). No DOM test environment: the view renders
// to static HTML and the markup is read. Paths and devices are invented.

import { describe, expect, test } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import type { VaultConflict } from "@/lib/api";
import { rowFocus } from "@/lib/focus";
import VaultPage from "@/pages/VaultPage";
import { VaultConflictsView } from "./VaultConflictsPanel";

const ROWS: VaultConflict[] = [
  {
    id: 3,
    note_path: "3-Projects/Alpha/index.md",
    conflict_path: "3-Projects/Alpha/index.sync-conflict-20261101-101010-ABCDEFG.md",
    device: "ABCDEFG",
    reason: "both copies were edited",
    detected_at: "2026-11-01T10:10:10Z",
  },
  { id: 4, note_path: null, conflict_path: null, device: "ABCDEFG", reason: "the note is excluded", detected_at: "2026-11-02T10:10:10Z" },
];

const view = (param: string | null, rows: VaultConflict[] | null = ROWS) =>
  renderToStaticMarkup(
    <VaultConflictsView data={rows} error={null} loading={rows === null} focus={rowFocus(param, rows ? rows.map((r) => r.id) : null)} />,
  );

const marked = (html: string, id: number) => new RegExp(`<li id="focus-conflict-${id}" class="[^"]*ring-1`).test(html);

describe("VaultConflictsView", () => {
  test("?conflict=N marks the open conflict", () => {
    const html = view("3");
    expect(marked(html, 3)).toBe(true);
    expect(marked(html, 4)).toBe(false);
    expect(html).toContain("3-Projects/Alpha/index.md");
    expect(html).toContain("both copies were edited");
    expect(html).not.toContain("is not open");
  });

  test("a conflict on an excluded note shows its number without paths", () => {
    const html = view("4");
    expect(marked(html, 4)).toBe(true);
    expect(html).toContain("(excluded note)");
  });

  test("a conflict that is no longer open is reported, not marked", () => {
    const html = view("9");
    expect(html).toContain("conflict #9 is not open");
    expect(html.match(/ring-1/g)).toBeNull();
    expect(view("9", [])).toContain("No open sync conflicts.");
    // While loading nothing is claimed missing.
    expect(view("9", null)).not.toContain("is not open");
  });
});

describe("VaultPage", () => {
  test("/vault?conflict=N opens the conflicts tab", () => {
    const at = (url: string) =>
      renderToStaticMarkup(
        <MemoryRouter initialEntries={[url]}>
          <Routes>
            <Route path="/vault" element={<VaultPage />} />
            <Route path="/vault/:tab" element={<VaultPage />} />
          </Routes>
        </MemoryRouter>,
      );
    expect(at("/vault?conflict=3")).toContain("Sync conflicts the resolver could not merge");
    expect(at("/vault/conflicts")).toContain("Sync conflicts the resolver could not merge");
    expect(at("/vault")).not.toContain("Sync conflicts the resolver could not merge");
  });
});
