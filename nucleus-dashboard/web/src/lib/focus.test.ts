import { describe, expect, test } from "vitest";
import { agentsFocus, linkedNumber, reminderFocus } from "./focus";

const ALL = ["active", "pending", "paused", "fired", "cancelled"];

describe("deep links (ADR-046)", () => {
  test("a parameter names a positive number, with or without #", () => {
    expect(linkedNumber("21")).toBe(21);
    expect(linkedNumber("#21")).toBe(21);
    expect(linkedNumber(" 7 ")).toBe(7);
    for (const bad of [null, "", "0", "-3", "1.5", "2e3", "abc", "9".repeat(20)]) expect(linkedNumber(bad)).toBeNull();
  });

  test("the reminders page shows the linked reminder's status", () => {
    const visible = new Set(["active", "pending"]);
    expect(reminderFocus(null, [], visible, ALL)).toBeNull();
    // Still loading.
    expect(reminderFocus("21", null, visible, ALL)).toEqual({ id: 21, found: false, show: [] });
    // Visible already.
    expect(reminderFocus("21", [{ id: 21, status: "active" }], visible, ALL)).toEqual({ id: 21, found: true, show: [] });
    // A paused reminder: its status is turned on.
    expect(reminderFocus("21", [{ id: 21, status: "paused" }], visible, ALL)).toEqual({ id: 21, found: true, show: ["paused"] });
    // Not in the list: every hidden status, so fired and cancelled rows load.
    expect(reminderFocus("21", [{ id: 3, status: "active" }], visible, ALL)).toEqual({ id: 21, found: false, show: ["paused", "fired", "cancelled"] });
    // Not in the list with everything shown: not found.
    expect(reminderFocus("21", [], new Set(ALL), ALL)).toEqual({ id: 21, found: false, show: [] });
  });

  test("the agents page reads its three parameters", () => {
    expect(agentsFocus(new URLSearchParams("knowledge=6"))).toEqual({ knowledge: 6, review: null, autoEdit: null });
    expect(agentsFocus(new URLSearchParams("review=7&auto_edit=%238"))).toEqual({ knowledge: null, review: 7, autoEdit: 8 });
    expect(agentsFocus(new URLSearchParams("review=x"))).toEqual({ knowledge: null, review: null, autoEdit: null });
  });
});
