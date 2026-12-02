import { describe, expect, test } from "vitest";
import { agentsFocus, linkedNumber, needsYouFocus, reminderFocus, rowFocus } from "./focus";
import { clock, initial, LENGTH, pause, remaining, reset, restore, skip, start, tick } from "./focus";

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

  test("a list loaded whole marks the linked row or says it is not there", () => {
    expect(rowFocus(null, [1, 2])).toBeNull();
    expect(rowFocus("x", [1, 2])).toBeNull();
    expect(rowFocus("2", null)).toEqual({ id: 2, loaded: false, found: false });
    expect(rowFocus("#2", [1, 2])).toEqual({ id: 2, loaded: true, found: true });
    expect(rowFocus("3", [1, 2])).toEqual({ id: 3, loaded: true, found: false });
  });

  test("the needs-you page reads ?backup and ?application", () => {
    expect(needsYouFocus(new URLSearchParams(""))).toBeNull();
    expect(needsYouFocus(new URLSearchParams("backup=4"))).toEqual({ kind: "backup", param: "4" });
    expect(needsYouFocus(new URLSearchParams("application=8"))).toEqual({ kind: "job_application", param: "8" });
  });
});


const MIN = 60_000;

test("a focus session runs, pauses and resumes with the time it had left", () => {
  let state = start(initial("2030-01-01"), 0);
  expect(remaining(state, 10 * MIN)).toBe(15 * MIN);
  state = pause(state, 10 * MIN);
  expect(remaining(state, 99 * MIN)).toBe(15 * MIN);
  state = start(state, 100 * MIN);
  expect(state.endsAt).toBe(115 * MIN);
  expect(reset(state)).toMatchObject({ endsAt: null, left: LENGTH.focus });
});

test("finished sessions lead to short breaks and every fourth to a long one", () => {
  let state = initial("2030-01-01");
  const phases: string[] = [];
  for (let round = 0; round < 4; round++) {
    state = start(state, 0);
    const focus = tick(state, LENGTH.focus, "2030-01-01");
    expect(focus.ended).toBe("focus");
    phases.push(focus.state.phase);
    state = start(focus.state, 0);
    const rest = tick(state, LENGTH.long, "2030-01-01");
    expect(rest.state).toMatchObject({ phase: "focus", endsAt: null });
    state = rest.state;
  }
  expect(phases).toEqual(["short", "short", "short", "long"]);
  expect(state.done).toBe(4);
  // A skipped break counts nothing and returns to focus.
  expect(skip({ ...state, phase: "short" })).toMatchObject({ phase: "focus", done: 4 });
  expect(skip(state)).toBe(state);
});

test("a stopped timer never ends and a new day starts the count again", () => {
  const state = { ...initial("2030-01-01"), done: 3 };
  expect(tick(state, 99 * MIN, "2030-01-01").ended).toBeUndefined();
  expect(tick(state, 0, "2030-01-02").state.done).toBe(0);
  expect(restore(JSON.stringify(state), "2030-01-02").done).toBe(0);
  expect(restore("not json", "2030-01-01")).toEqual(initial("2030-01-01"));
  expect(clock(LENGTH.focus)).toBe("25:00");
  expect(clock(61_001)).toBe("1:02");
});
