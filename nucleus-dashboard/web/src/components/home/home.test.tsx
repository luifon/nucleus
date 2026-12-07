import { renderToStaticMarkup } from "react-dom/server";
import { expect, test } from "vitest";
import type { AttentionRow } from "@/lib/api/generated/AttentionRow";
import type { AttentionHome } from "@/lib/api/generated/AttentionHome";
import { historyDetails, keepEditedRow, OfflineNote, OfflineNotes, OfflineNoteWritten, shownList } from "./AttentionWidget";
import { isOfflineNote } from "@/lib/api/home";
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

test("offline notes and conflict copies are listed apart from the list", () => {
  const html = renderToStaticMarkup(<OfflineNotes timezone="UTC" block={{
    label: "offline notes, not yet on the list", folder: "/vault/0-Inbox/Needs-me",
    notes: [
      { file: "2026-12-06 140000 Water the plants.md", title: "Water the plants", modified: "2026-12-06T14:00:00Z" },
      { file: "Trip.sync-conflict-20261206-140100-ABC.md", title: "Book hotel", modified: "2026-12-06T14:01:00Z",
        note: "A Syncthing conflict copy; it is not filed." },
    ],
  }} />);
  expect(html).toContain("offline notes, not yet on the list");
  expect(html).toContain("Water the plants");
  expect(html).toContain("Book hotel");
  expect(html).toContain("conflict copy");
});

test("a task written as an offline note shows the note's path and that it is waiting", () => {
  const html = renderToStaticMarkup(<OfflineNoteWritten onClose={() => {}} reply={{
    offline_note: { label: "offline notes, not yet on the list", file: "2026-12-07 101500 Buy oat milk.md",
      path: "/vault/0-Inbox/Needs-me/2026-12-07 101500 Buy oat milk.md", state: "waiting" },
    note: "The homelab is not reachable (test). The task was written as the note 2026-12-07 101500 Buy oat milk.md.",
  }} />);
  expect(html).toContain("/vault/0-Inbox/Needs-me/2026-12-07 101500 Buy oat milk.md");
  expect(html).toContain("waiting in the notes folder; the homelab adds the task when the note reaches it");
  expect(html).toContain("The homelab is not reachable (test).");
  expect(isOfflineNote({ offline_note: { label: "", file: "", path: "", state: "waiting" }, note: "" })).toBe(true);
});

test("with no answer and no copy there is no list, so no counts and no empty view", () => {
  const unavailable = { categories: [], rows: [], attention: [], by_date: [], overdue: 0, urgent: 0,
    origin: { source: "unavailable", note: "The homelab is not reachable." } } as AttentionHome;
  expect(shownList(unavailable)).toBeNull();
  const copy = { ...unavailable, origin: { source: "snapshot", taken_at: "2026-12-06T14:05:00Z" } } as AttentionHome;
  expect(shownList(copy)).toBe(copy);
  expect(shownList(undefined)).toBeNull();
});

test("only the affected widget renders a settings note", () => {
  expect(renderToStaticMarkup(<SettingWarning active />)).toContain("Using defaults");
  expect(renderToStaticMarkup(<SettingWarning active={false} />)).toBe("");
});
