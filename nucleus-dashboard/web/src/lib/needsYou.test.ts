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
  since: null,
});

describe("groupByKind", () => {
  test("groups in kind order and leaves out empty kinds", () => {
    const g = groupByKind([line("backup", 2), line("session_start", 9), line("session_start", 3)]);
    expect(g.map((x) => x.kind)).toEqual(["session_start", "backup"]);
    expect(g[0].lines.map((l) => l.number)).toEqual([9, 3]);
    expect(g[1].label).toBe("off-site backup");
  });
  test("a kind from a newer API still shows, last", () => {
    const g = groupByKind([line("new_kind" as NeedsYouLine["kind"], 1), line("session_start", 2)]);
    expect(g.map((x) => x.label)).toEqual(["sessions that do not start", "new kind"]);
  });
});

describe("counts", () => {
  test("waiting count and badge", () => {
    expect(waitingCount(null)).toBe(0);
    expect(waitingCount({ lines: [line("backup", 1)], unreadable: ["off-site backup"] })).toBe(1);
    expect(badgeText(0)).toBeNull();
    expect(badgeText(7)).toBe("7");
    expect(badgeText(120)).toBe("99+");
  });
});

describe("safeRoute", () => {
  test("only same-origin paths are followed", () => {
    expect(safeRoute("/needs-you?backup=3")).toBe("/needs-you?backup=3");
    expect(safeRoute("//evil.example/x")).toBe("/needs-you");
    expect(safeRoute("https://evil.example")).toBe("/needs-you");
    expect(safeRoute("/\\evil")).toBe("/needs-you");
  });
});
