import { renderToStaticMarkup } from "react-dom/server";
import { expect, test } from "vitest";
import type { AttentionRow } from "@/lib/api/generated/AttentionRow";
import { historyDetails, keepEditedRow, OfflineNote, PendingAdds } from "./AttentionWidget";
import { dateInput, displayDate, SettingWarning } from "./shared";

test("history shows who changed each field and both values", () => {
  expect(historyDetails({ actor: "operator", changes: {
    title: { old: "Original", new: "Revised" },
    source_url: { old: "https://example.invalid", new: null },
  } }, "updated")).toEqual([
    "operator", "Title changed from Original to Revised", "Source URL changed from https://example.invalid to unset",
  ]);
  expect(historyDetails({ status: "completed" }, "updated")).toEqual(["completed"]);
});

test("a refresh keeps the open editor's row after the task leaves the filter", () => {
  const draft = { item: { id: "example", updated_at: "first" } } as AttentionRow;
  const completed = { item: { id: "example", updated_at: "second", status: "completed" } } as AttentionRow;
  expect(keepEditedRow([], [completed], draft)).toEqual([completed]);
  expect(keepEditedRow([completed], [completed], draft)).toEqual([completed]);
  expect(keepEditedRow([], [completed], null)).toEqual([]);
});

test("a malformed imported date has a display fallback and an empty date editor", () => {
  expect(displayDate("undated import", "UTC")).toBe("Date unavailable");
  expect(dateInput("undated import", "UTC")).toBe("");
  expect(displayDate("2025-02-30", "UTC")).toBe("Date unavailable");
  expect(dateInput("2025-01-02T02:00:00+00:00", "America/Los_Angeles")).toBe("2025-01-01");
});

test("a list read from the homelab's copy says so with the date and time of the copy", () => {
  const html = renderToStaticMarkup(<OfflineNote timezone="UTC"
    origin={{ source: "snapshot", taken_at: "2026-12-06T14:05:00Z", note: "The homelab is not reachable." }} />);
  expect(html).toContain("Homelab offline, copy of");
  expect(html).toContain("2026");
  expect(html).toMatch(/14:05|02:05/);
  expect(renderToStaticMarkup(<OfflineNote timezone="UTC" origin={{ source: "homelab" }} />)).toBe("");
  // No answer and no usable copy: the empty list says it cannot be shown.
  expect(renderToStaticMarkup(<OfflineNote timezone="UTC"
    origin={{ source: "unavailable", note: "The homelab is not reachable." }} />)).toContain("the list cannot be shown");
});

test("pending adds and failed files are listed apart from the list", () => {
  const html = renderToStaticMarkup(<PendingAdds timezone="UTC" block={{
    label: "pending, not yet on the list",
    adds: [{ file: "add-1.json", title: "Water the plants", category: "Home", made_at: "2026-12-06T14:00:00Z" }],
    failed: [{ file: "add-2.json", title: "Book hotel", reason: "category not found: Trips" }],
    changes: [],
  }} />);
  expect(html).toContain("pending, not yet on the list");
  expect(html).toContain("Water the plants");
  expect(html).toContain("Not applied: Book hotel");
  expect(html).toContain("category not found: Trips");
});

test("changes without a confirmed outcome are listed with their outcome", () => {
  const html = renderToStaticMarkup(<PendingAdds timezone="UTC" block={{
    label: "pending, not yet on the list", adds: [], failed: [],
    changes: [
      { op_id: "a", command: "edit t1", made_at: "2026-12-06T14:00:00Z", outcome: "unconfirmed", note: "No answer yet." },
      { op_id: "b", command: "edit t2", made_at: "2026-12-06T14:01:00Z", outcome: "applied", note: "It was made." },
    ],
  }} />);
  expect(html).toContain("Not confirmed");
  expect(html).toContain("No answer yet.");
  expect(html).toContain("Made");
});

test("only the affected widget renders a settings note", () => {
  expect(renderToStaticMarkup(<SettingWarning active />)).toContain("Using defaults");
  expect(renderToStaticMarkup(<SettingWarning active={false} />)).toBe("");
});
