// Static render of the automatic-edit list (no DOM environment, as in
// NeedsYouPage.test.tsx): the edit an ADR-046 link names is marked.

import { describe, expect, test } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import type { AutoEdit } from "@/lib/api/agents";
import { FOCUS_RING, focusId } from "@/lib/focus";
import { AutoEditsView } from "./AutoEditsSection";

const edit = (id: number): AutoEdit => ({
  id,
  kind: "knowledge",
  name: `TARGET-${id}`,
  suggestion_id: 40 + id,
  review_identified: true,
  reviewer: "codex",
  applied_at: "2026-11-11T09:00:00.000Z",
  reverted_at: null,
  commit_sha: null,
  revert_reason: null,
});

describe("automatic edits on the agents page", () => {
  test("an edit with an unidentified review is labelled", () => {
    const html = renderToStaticMarkup(<AutoEditsView list={[{ ...edit(1), review_identified: false }]} focus={null} />);
    expect(html).toContain("review not identified");
  });

  test("the linked edit is marked and has its anchor", () => {
    const html = renderToStaticMarkup(<AutoEditsView list={[edit(2), edit(1)]} focus={1} />);
    expect(html).toContain(`id="${focusId("auto-edit", 1)}"`);
    const marked = html.split("<div").filter((d) => d.includes(FOCUS_RING));
    expect(marked).toHaveLength(1);
    expect(marked[0]).toContain(focusId("auto-edit", 1));
    expect(html).not.toContain("is not among");
  });

  test("a revert after a failed item is named as such (ADR-049 C10)", () => {
    const html = renderToStaticMarkup(
      <AutoEditsView list={[{ ...edit(3), reverted_at: "2026-11-12T09:00:00.000Z", revert_reason: "failure" }]} focus={null} />,
    );
    expect(html).toContain(" after a failed item");
  });

  test("a link to an edit that is not listed says so; no link and no edits renders nothing", () => {
    expect(renderToStaticMarkup(<AutoEditsView list={[edit(2)]} focus={9} />)).toContain("automatic edit #9 is not among the newest edits");
    expect(renderToStaticMarkup(<AutoEditsView list={[]} focus={null} />)).toBe("");
  });
});
