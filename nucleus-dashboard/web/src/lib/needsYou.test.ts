import { describe, expect, test } from "vitest";
import type { NeedsYouLine } from "./api/needsYou";
import { badgeText, groupByKind, safeRoute, waitingCount } from "./needsYou";

const line = (kind: NeedsYouLine["kind"], number: number): NeedsYouLine => ({
  kind,
  number,
  text: `${kind} #${number}`,
  state: "s",
  recommendation: "r",
  route: `/x?n=${number}`,
  source_label: null,
  source_text: null,
  since: null,
});

describe("groupByKind", () => {
  test("groups in kind order and leaves out empty kinds", () => {
    const g = groupByKind([line("failed_fire", 2), line("login_step", 9), line("login_step", 3)]);
    expect(g.map((x) => x.kind)).toEqual(["login_step", "failed_fire"]);
    expect(g[0].lines.map((l) => l.number)).toEqual([9, 3]);
    expect(g[1].label).toBe("failed reminder fires");
  });
  test("a kind from a newer API still shows, last", () => {
    const g = groupByKind([line("new_kind" as NeedsYouLine["kind"], 1), line("login_step", 2)]);
    expect(g.map((x) => x.label)).toEqual(["login steps", "new kind"]);
  });
});

describe("counts", () => {
  test("waiting count and badge", () => {
    expect(waitingCount(null)).toBe(0);
    expect(waitingCount({ lines: [line("login_step", 1)], unreadable: ["reminders"] })).toBe(1);
    expect(badgeText(0)).toBeNull();
    expect(badgeText(7)).toBe("7");
    expect(badgeText(120)).toBe("99+");
  });
});

describe("safeRoute", () => {
  test("only same-origin paths are followed", () => {
    expect(safeRoute("/logins?request=3")).toBe("/logins?request=3");
    expect(safeRoute("//evil.example/x")).toBe("/needs-you");
    expect(safeRoute("https://evil.example")).toBe("/needs-you");
    expect(safeRoute("/\\evil")).toBe("/needs-you");
  });
});
