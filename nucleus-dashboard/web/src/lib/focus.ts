
// Focus timer (pomodoro) for the Home toolbar. Pure state changes, so the
// timing rules are tested without a clock or the DOM. The Obsidian Home
// plugin keeps a copy of these rules in its own main.js.

export type Phase = "focus" | "short" | "long";

export const LENGTH: Record<Phase, number> = { focus: 25 * 60_000, short: 5 * 60_000, long: 15 * 60_000 };
/** A long break follows every fourth finished focus session. */
export const LONG_EVERY = 4;

export type FocusState = {
  phase: Phase;
  /** Epoch milliseconds when the running phase ends; null while stopped. */
  endsAt: number | null;
  /** Milliseconds left while stopped. */
  left: number;
  /** Focus sessions finished on `day`. */
  done: number;
  day: string;
};

export const initial = (day: string): FocusState => ({ phase: "focus", endsAt: null, left: LENGTH.focus, done: 0, day });

export const remaining = (state: FocusState, now: number) =>
  state.endsAt === null ? state.left : Math.max(0, state.endsAt - now);

export const start = (state: FocusState, now: number): FocusState =>
  state.endsAt === null ? { ...state, endsAt: now + state.left } : state;

export const pause = (state: FocusState, now: number): FocusState =>
  state.endsAt === null ? state : { ...state, endsAt: null, left: remaining(state, now) };

/** The current phase from its full length again, stopped. */
export const reset = (state: FocusState): FocusState => ({ ...state, endsAt: null, left: LENGTH[state.phase] });

/** A new local day starts the count again. */
export const today = (state: FocusState, day: string): FocusState => (state.day === day ? state : { ...state, done: 0, day });

function next(state: FocusState, counted: boolean): FocusState {
  if (state.phase !== "focus") return { ...state, phase: "focus", endsAt: null, left: LENGTH.focus };
  const done = state.done + (counted ? 1 : 0);
  const phase: Phase = counted && done % LONG_EVERY === 0 ? "long" : "short";
  return { ...state, phase, endsAt: null, left: LENGTH[phase], done };
}

/** Leave a break before it ends. */
export const skip = (state: FocusState): FocusState => (state.phase === "focus" ? state : next(state, false));

/**
 * The state after time passes. `ended` names a phase that ran out, so the
 * caller notifies once; the next phase waits stopped for the operator.
 */
export function tick(state: FocusState, now: number, day: string): { state: FocusState; ended?: Phase } {
  const current = today(state, day);
  if (current.endsAt === null || remaining(current, now) > 0) return { state: current };
  return { state: next(current, true), ended: current.phase };
}

export function clock(ms: number) {
  const seconds = Math.ceil(ms / 1000);
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
}

export const PHASE_NAME: Record<Phase, string> = { focus: "Focus", short: "Break", long: "Long break" };

/** Parse a stored state; anything unreadable starts fresh. */
export function restore(raw: string | null, day: string): FocusState {
  try {
    const value = JSON.parse(raw ?? "null") as FocusState | null;
    if (value && value.phase in LENGTH && typeof value.left === "number" && typeof value.done === "number") return today(value, day);
  } catch { /* start fresh */ }
  return initial(day);
}
