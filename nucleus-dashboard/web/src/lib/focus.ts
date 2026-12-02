// Deep links from "what needs you" (ADR-046): `/reminders?reminder=N`,
// `/agents?knowledge=N`, `/agents?review=N`, `/agents?auto_edit=N`,
// `/vault?conflict=N`, `/needs-you?backup=N`, `/needs-you?application=N`.
// The page finds the named row, makes it visible, scrolls to it and marks
// it, or says that it is not in the list.

import { useEffect, useRef } from "react";

/** The class that marks the linked row. */
export const FOCUS_RING = "ring-1 ring-[var(--color-nucleus-accent)]";

/** The number a `?name=` parameter names ("7" or "#7"), or null. */
export function linkedNumber(param: string | null): number | null {
  if (!param) return null;
  const t = param.trim().replace(/^#/, "");
  if (!/^\d+$/.test(t)) return null;
  const n = Number(t);
  return Number.isSafeInteger(n) && n > 0 ? n : null;
}

export type ReminderFocus = {
  id: number;
  /** The reminder is in the loaded list. */
  found: boolean;
  /** Statuses to turn on so it shows (its own, or every hidden one while
   *  it was not found: the list fetches fired and cancelled rows only when
   *  they are shown). */
  show: string[];
};

/** What the reminders page does for `?reminder=N`. `list` is null while it
 *  loads. */
export function reminderFocus(
  param: string | null,
  list: { id: number; status: string }[] | null,
  visible: ReadonlySet<string>,
  statuses: readonly string[],
): ReminderFocus | null {
  const id = linkedNumber(param);
  if (id === null) return null;
  if (!list) return { id, found: false, show: [] };
  const r = list.find((x) => x.id === id);
  if (r) return { id, found: true, show: visible.has(r.status) ? [] : [r.status] };
  return { id, found: false, show: statuses.filter((s) => !visible.has(s)) };
}

/** The rows the agents page links to. */
export type AgentsFocus = { knowledge: number | null; review: number | null; autoEdit: number | null };

export function agentsFocus(params: URLSearchParams): AgentsFocus {
  return {
    knowledge: linkedNumber(params.get("knowledge")),
    review: linkedNumber(params.get("review")),
    autoEdit: linkedNumber(params.get("auto_edit")),
  };
}

/** A linked row of a list that is loaded whole (every open item). */
export type RowFocus = {
  id: number;
  /** The list is loaded. */
  loaded: boolean;
  /** The row is in the loaded list. */
  found: boolean;
};

/** What a page does for `?name=N` over a list of row numbers; `ids` is
 *  null while the list loads. */
export function rowFocus(param: string | null, ids: readonly number[] | null): RowFocus | null {
  const id = linkedNumber(param);
  if (id === null) return null;
  if (!ids) return { id, loaded: false, found: false };
  return { id, loaded: true, found: ids.includes(id) };
}

/** The parameters of the "what needs you" page and the kind of line each
 *  one names (the kinds whose item has no page of its own). */
export const NEEDS_YOU_PARAMS = [
  { param: "backup", kind: "backup" },
  { param: "application", kind: "job_application" },
  { param: "model", kind: "model" },
] as const;

export type NeedsYouFocus = { kind: (typeof NEEDS_YOU_PARAMS)[number]["kind"]; param: string };

/** The first "what needs you" parameter present, with its kind. */
export function needsYouFocus(params: URLSearchParams): NeedsYouFocus | null {
  for (const p of NEEDS_YOU_PARAMS) {
    const v = params.get(p.param);
    if (v !== null) return { kind: p.kind, param: v };
  }
  return null;
}

/** The element id of a linked row. */
export const focusId = (kind: string, n: number) => `focus-${kind}-${n}`;

/** Scroll the element `id` into view once, when it is present. */
export function useScrollIntoView(id: string | null) {
  const done = useRef<string | null>(null);
  useEffect(() => {
    if (!id || done.current === id) return;
    const el = document.getElementById(id);
    if (el) {
      el.scrollIntoView({ behavior: "smooth", block: "center" });
      done.current = id;
    }
  });
}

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
