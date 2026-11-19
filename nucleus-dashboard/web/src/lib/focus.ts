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
