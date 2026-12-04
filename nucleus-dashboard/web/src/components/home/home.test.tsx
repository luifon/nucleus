import { renderToStaticMarkup } from "react-dom/server";
import { expect, test } from "vitest";
import type { AttentionRow } from "@/lib/api/generated/AttentionRow";
import { historyDetails, keepEditedRow } from "./AttentionWidget";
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

test("only the affected widget renders a settings note", () => {
  expect(renderToStaticMarkup(<SettingWarning active />)).toContain("Using defaults");
  expect(renderToStaticMarkup(<SettingWarning active={false} />)).toBe("");
});
