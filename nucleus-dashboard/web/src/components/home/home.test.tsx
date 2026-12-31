import { readFileSync } from "node:fs";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, test } from "vitest";
import type { AttentionRow } from "@/lib/api/generated/AttentionRow";
import type { AttentionHome } from "@/lib/api/generated/AttentionHome";
import { categoryCounts, historyDetails, keepEditedRow, OfflineNote, OfflineNotes, OfflineNoteWritten, shownList } from "./AttentionWidget";
import { isOfflineNote } from "@/lib/api/home";
import { dateInput, displayDate, SettingWarning } from "./shared";
import { CalendarGrid, DeliveryNote, emptyDayText } from "./CalendarWidget";
import type { Calendar } from "@/lib/api/generated/Calendar";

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

test("the category filter counts the open tasks of every category, whatever is selected", () => {
  const row = (category: string, visible: boolean) => ({ item: { category }, visible }) as AttentionRow;
  const home = { categories: ["Garden", "Boat", "Choir"],
    rows: [row("Garden", true), row("Boat", false), row("Garden", true), row("Garden", false), row("Choir", true)] };
  const counts = [["Garden", 2], ["Boat", 0], ["Choir", 1]];
  expect(categoryCounts(home, [])).toEqual(counts);
  expect(categoryCounts(home, ["Boat"])).toEqual(counts);
  expect(categoryCounts(home, ["Removed"])).toEqual([...counts, ["Removed", 0]]);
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
    label: "offline notes, not yet on the list", folder: "/vault/2-Daily-Notes/_needs-me",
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
      path: "/vault/2-Daily-Notes/_needs-me/2026-12-07 101500 Buy oat milk.md", state: "waiting" },
    note: "The homelab is not reachable (test). The task was written as the note 2026-12-07 101500 Buy oat milk.md.",
  }} />);
  expect(html).toContain("/vault/2-Daily-Notes/_needs-me/2026-12-07 101500 Buy oat milk.md");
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

// A delivered calendar file (ADR-054), invented data.
function delivered(overrides: Partial<Calendar> = {}): Calendar {
  return {
    calendars: ["Work"],
    events: [{ title: "Budget review", calendar: "Work", start: "2026-12-15T13:00:00Z", end: "2026-12-15T13:45:00Z",
      allDay: false, location: null, attendees: [], link: null, reply: null }],
    days: ["2026-12-14", "2026-12-15", "2026-12-16", "2026-12-17", "2026-12-18", "2026-12-19", "2026-12-20"]
      .map((date) => ({ date, events: date === "2026-12-15" ? [0] : [], delivered: true })),
    source: "file", state: "fresh", asOf: "2026-12-09T21:15:00Z", writtenInFuture: false,
    rangeStart: "2026-11-25T00:00:00Z", rangeEnd: "2027-01-24T00:00:00Z", problem: null,
    ...overrides,
  };
}

test("the delivered calendar's as-of line follows its state", () => {
  const fresh = renderToStaticMarkup(<DeliveryNote timezone="UTC" feed={delivered()} />);
  expect(fresh).toContain("Calendar as of");
  expect(fresh).toContain("21:15");
  expect(fresh).toContain("(fresh)");
  expect(fresh).not.toContain("home-warning");
  for (const state of ["late", "old"] as const) {
    const html = renderToStaticMarkup(<DeliveryNote timezone="UTC" feed={delivered({ state })} />);
    expect(html).toContain("home-warning");
    expect(html).toContain("Calendar from");
    expect(html).toContain("21:15");
    expect(html).toContain(`(${state})`);
  }
  const future = renderToStaticMarkup(<DeliveryNote timezone="UTC" feed={delivered({ state: "late", writtenInFuture: true })} />);
  expect(future).toContain("that time is in the future");
  expect(future).toContain("home-warning");
  // The time is shown in the dashboard's zone.
  expect(renderToStaticMarkup(<DeliveryNote timezone="Asia/Tokyo" feed={delivered()} />)).toContain("06:15");
  // State none: no time, and the day list says nothing was delivered.
  const none = delivered({ state: "none", asOf: null, events: [], calendars: [], rangeStart: null, rangeEnd: null });
  none.days = none.days.map((day) => ({ ...day, events: [], delivered: false }));
  expect(renderToStaticMarkup(<DeliveryNote timezone="UTC" feed={none} />)).toBe("");
  expect(emptyDayText(none, "2026-12-14", false)).toBe("No calendar delivered");
  // The live source has no line.
  expect(renderToStaticMarkup(<DeliveryNote timezone="UTC" feed={delivered({ source: "live", state: null, asOf: null })} />)).toBe("");
});

test("a failed read on the Mac newer than the file adds a second line", () => {
  const html = renderToStaticMarkup(<DeliveryNote timezone="UTC" feed={delivered({
    state: "late", problem: { triedAt: "2026-12-09T22:00:00Z", reason: "calendar access was refused" },
  })} />);
  expect(html).toContain("Calendar from");
  expect(html).toContain("The Mac could not read the calendar at");
  expect(html).toContain("22:00");
  expect(html).toContain(": calendar access was refused");
  expect(renderToStaticMarkup(<DeliveryNote timezone="UTC" feed={delivered()} />)).not.toContain("could not read");
});

test("a day the file does not cover is drawn as not delivered in the week and the month view", () => {
  const props = { timezone: "UTC", visible: () => true, tintFor: () => "#fff", onSelect: () => {} };
  const week = delivered();
  week.days[0] = { ...week.days[0], delivered: false };
  const weekly = renderToStaticMarkup(<CalendarGrid {...props} feed={week} day="2026-12-15" monthly={false} />);
  expect(weekly.match(/home-not-delivered"/g)).toHaveLength(1);
  expect(weekly).toContain("not delivered</small>");
  expect(weekly).toContain("December 14, not delivered");
  expect(weekly).toContain("December 15, has events");
  expect(emptyDayText(week, "2026-12-14", false)).toContain("Not delivered");
  expect(emptyDayText(week, "2026-12-16", false)).toBe("No meetings for this day.");

  const dates = Array.from({ length: 42 }, (_, index) =>
    new Date(Date.UTC(2026, 9, 26 + index)).toISOString().slice(0, 10));
  const month = delivered({ days: dates.map((date) => ({ date, events: [], delivered: date >= "2026-11-26" })) });
  const monthly = renderToStaticMarkup(<CalendarGrid {...props} feed={month} day="2026-11-27" monthly />);
  // 2026-10-26 to 2026-11-25 are 31 days not delivered; the October ones are also outside the month.
  expect(monthly.match(/not delivered<\/small>/g)).toHaveLength(31);
  expect(monthly).toContain("class=\"home-outside-month home-not-delivered\"");
  expect(monthly).toContain("November 25, not delivered");
  expect(monthly).not.toContain("November 26, not delivered");
  // The live source marks no day.
  const live = renderToStaticMarkup(<CalendarGrid {...props} feed={delivered({ source: "live", state: null })} day="2026-12-15" monthly={false} />);
  expect(live).not.toContain("not delivered");
});

// home.css as text: the tests render markup without a style engine, so
// they pin the rules that keep these cells and lines usable.
const homeCss = readFileSync(new URL("../../pages/home.css", import.meta.url), "utf8");

test("a selected day that is not delivered keeps its hatch in the week and the month view", () => {
  const props = { timezone: "UTC", visible: () => true, tintFor: () => "#fff", onSelect: () => {} };
  const week = delivered();
  week.days[0] = { ...week.days[0], delivered: false };
  const weekly = renderToStaticMarkup(<CalendarGrid {...props} feed={week} day="2026-12-14" monthly={false} />);
  expect(weekly).toContain("class=\"home-not-delivered\" aria-pressed=\"true\"");
  const dates = Array.from({ length: 42 }, (_, index) =>
    new Date(Date.UTC(2026, 9, 26 + index)).toISOString().slice(0, 10));
  const month = delivered({ days: dates.map((date) => ({ date, events: [], delivered: date >= "2026-11-26" })) });
  const monthly = renderToStaticMarkup(<CalendarGrid {...props} feed={month} day="2026-11-25" monthly />);
  expect(monthly).toContain("class=\"home-not-delivered\" aria-pressed=\"true\"");
  // The pressed rule of every button sets a background; the rule for a
  // pressed undelivered day is more specific and keeps the hatch.
  const pressed = homeCss.match(/\.home-page \.home-calendar-grid \.home-not-delivered\[aria-pressed=true\] \{([^}]*)\}/);
  expect(pressed?.[1]).toContain("background: var(--home-hatch),");
  expect(homeCss).toMatch(/\.home-calendar-grid \.home-not-delivered \{[^}]*background: var\(--home-hatch\);/);
});

test("a long failure reason is held to three lines and stays whole in the title", () => {
  const reason = "the calendar store answered with an invented error ".repeat(60).trim();
  const html = renderToStaticMarkup(<DeliveryNote timezone="UTC" feed={delivered({
    state: "late", problem: { triedAt: "2026-12-09T22:00:00Z", reason },
  })} />);
  expect(html).toContain("class=\"home-warning home-calendar-problem\"");
  expect(html).toContain(`title="The Mac could not read the calendar at`);
  expect(html.match(new RegExp(reason, "g"))).toHaveLength(2);
  expect(html).toContain("tabindex=\"0\"");
  const rule = homeCss.match(/\.home-page \.home-calendar-problem \{([^}]*)\}/);
  expect(rule?.[1]).toContain("max-height: calc(3 * 1.45em + 12px)");
  expect(rule?.[1]).toContain("overflow-y: auto");
});

test("only the affected widget renders a settings note", () => {
  expect(renderToStaticMarkup(<SettingWarning active />)).toContain("Using defaults");
  expect(renderToStaticMarkup(<SettingWarning active={false} />)).toBe("");
});
