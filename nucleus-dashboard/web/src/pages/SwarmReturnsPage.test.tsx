import { expect, test } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import { ReturnRecords } from "./SwarmReturnsPage";

test("the return board offers only the stored code-built options and shows row text literally", () => {
  const html = renderToStaticMarkup(<ReturnRecords busy={false} onDecide={() => {}} data={{ records: [{
    id: "r1", node: "node-a", db: "tasks.db", table: "tasks", op: "insert", why: "needs review",
    options: ["keep-primary"], returning_after: { text: "<script>alert(1)</script> apply-update" }, primary_now: null,
  }], history: [] }} />);
  expect(html).toContain("Keep the primary&#x27;s row");
  expect(html).not.toContain("Apply the returning version");
  expect(html).not.toContain("<script>");
  expect(html).toContain("&lt;script&gt;");
  expect(html).not.toContain("<a ");
});
