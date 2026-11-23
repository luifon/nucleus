import { expect, test } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import { ReturnRecords } from "./SwarmReturnsPage";

test("the return board offers only the stored code-built options and shows row text literally", () => {
  const html = renderToStaticMarkup(<ReturnRecords busy={false} onDecide={() => {}} data={{ records: [{
    id: "r1", node: "node-a", db: "tasks.db", table: "tasks", op: "insert", why: "needs review",
    options: ["keep-primary"], dependencies: [], cannot_undo: {}, returning_after: { text: "<script>alert(1)</script> apply-update" }, primary_now: null, insert_withheld: null,
  }], history: [] }} />);
  expect(html).toContain("Keep the primary&#x27;s row");
  expect(html).not.toContain("Apply the returning version");
  expect(html).not.toContain("<script>");
  expect(html).toContain("&lt;script&gt;");
  expect(html).not.toContain("<a ");
});

test("an irreversible forward decision is labelled before the operator chooses it", () => {
  const html = renderToStaticMarkup(<ReturnRecords busy={false} onDecide={() => {}} data={{ records: [{
    id: "r2", node: "node-a", db: "tasks.db", table: "tasks", op: "update", why: null,
    options: ["keep-primary", "apply-update"], dependencies: [],
    cannot_undo: { "apply-update": "terminal-state floor: a finished task cannot be reopened" },
    returning_after: { status: "done" }, primary_now: { status: "queued" }, insert_withheld: null,
  }], history: [] }} />);
  expect(html).toContain("Apply the returning version");
  expect(html).toContain("Cannot be undone:");
  expect(html).toContain("terminal-state floor");
  expect(html).not.toContain("Add as a separate row");
});

test("the board says in one code-owned line why insert-as-new is not offered", () => {
  const line = "'insert as new' is not offered: this node already holds a row of outbound_queue with the same dedup_key (a unique key), so the insert would fail";
  const html = renderToStaticMarkup(<ReturnRecords busy={false} onDecide={() => {}} data={{ records: [{
    id: "r3", node: "node-a", db: "whatsapp.db", table: "outbound_queue", op: "insert", why: null,
    options: ["keep-primary"], dependencies: [], cannot_undo: {}, returning_after: { dedup_key: "k1" }, primary_now: null,
    insert_withheld: line,
  }], history: [] }} />);
  expect(html).toContain("is not offered: this node already holds a row of outbound_queue with the same dedup_key");
  expect(html).not.toContain("Add as a separate row");
  const plain = renderToStaticMarkup(<ReturnRecords busy={false} onDecide={() => {}} data={{ records: [{
    id: "r4", node: "node-a", db: "tasks.db", table: "tasks", op: "insert", why: null,
    options: ["keep-primary"], dependencies: [], cannot_undo: {}, returning_after: {}, primary_now: null, insert_withheld: null,
  }], history: [] }} />);
  expect(plain).not.toContain("is not offered");
});
