// Deep links from "what needs you" (ADR-046): `/reminders?reminder=N`,
// `/agents?knowledge=N`, `/agents?review=N`, `/agents?auto_edit=N`. The page
// finds the named row, makes it visible, scrolls to it and marks it.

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
