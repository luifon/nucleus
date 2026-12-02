import { expect, test } from "vitest";
import { clock, initial, LENGTH, pause, remaining, reset, restore, skip, start, tick } from "./focus";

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
