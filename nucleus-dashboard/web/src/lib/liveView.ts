// The live login view (ADR-045 §6): the operator's pointer and keys on the
// shown screencast frame, turned into the broker's input events in the
// page's CSS pixels. Pure helpers; the page wires them to the DOM.

import type { LiveInputEvent } from "./api/generated/LiveInputEvent";

/** Most events in one input request (the broker's limit). */
export const MAX_EVENTS = 64;
/** Longest text event (the broker's limit). */
export const MAX_TEXT = 256;

export type Box = { left: number; top: number; width: number; height: number };
export type PageSize = { width: number; height: number };
export type Mods = { altKey: boolean; ctrlKey: boolean; metaKey: boolean; shiftKey: boolean };

/** A pointer position on the shown frame (drawn with `object-fit:
 *  contain` inside `box`) in the page's CSS pixels; `null` outside the
 *  page (the letterbox bands included). */
export function toPage(clientX: number, clientY: number, box: Box, page: PageSize): { x: number; y: number } | null {
  if (box.width <= 0 || box.height <= 0 || page.width <= 0 || page.height <= 0) return null;
  const scale = Math.min(box.width / page.width, box.height / page.height);
  const left = box.left + (box.width - page.width * scale) / 2;
  const top = box.top + (box.height - page.height * scale) / 2;
  const x = (clientX - left) / scale;
  const y = (clientY - top) / scale;
  if (x < 0 || y < 0 || x > page.width || y > page.height) return null;
  return { x: Math.round(x * 10) / 10, y: Math.round(y * 10) / 10 };
}

/** CDP's modifier bits: Alt 1, Ctrl 2, Meta 4, Shift 8. */
export function modifiers(m: Mods): number {
  return (m.altKey ? 1 : 0) | (m.ctrlKey ? 2 : 0) | (m.metaKey ? 4 : 0) | (m.shiftKey ? 8 : 0);
}

/** A DOM mouse button as the broker's name. */
export function mouseButton(button: number): "left" | "middle" | "right" | null {
  return button === 0 ? "left" : button === 1 ? "middle" : button === 2 ? "right" : null;
}

const IGNORED_KEYS = new Set(["Dead", "Unidentified", "Process", "Compose"]);
const hasControl = (s: string) => [...s].some((c) => c.charCodeAt(0) < 0x20 || c.charCodeAt(0) === 0x7f);

/** A key press or release; `null` for keys the page should not get. A
 *  printable key types its character unless Ctrl or Meta is held. */
export function keyEvent(e: { key: string; code: string } & Mods, action: "down" | "up"): LiveInputEvent | null {
  if (IGNORED_KEYS.has(e.key) || e.key.length === 0 || e.key.length > 32 || hasControl(e.key)) return null;
  const printable = [...e.key].length === 1;
  const text = action === "down" && printable && !e.ctrlKey && !e.metaKey ? e.key : null;
  return { kind: "key", action, key: e.key, code: e.code.slice(0, 32), text, modifiers: modifiers(e) };
}

/** Pasted text as text events: control characters dropped, split at the
 *  broker's limit. */
export function textEvents(text: string): LiveInputEvent[] {
  const clean = [...text].filter((c) => !hasControl(c));
  const out: LiveInputEvent[] = [];
  for (let i = 0; i < clean.length; i += MAX_TEXT) {
    out.push({ kind: "text", text: clean.slice(i, i + MAX_TEXT).join("") });
  }
  return out;
}

/** Events in requests of at most `MAX_EVENTS`, in order. */
export function batches<T>(events: T[]): T[][] {
  const out: T[][] = [];
  for (let i = 0; i < events.length; i += MAX_EVENTS) out.push(events.slice(i, i + MAX_EVENTS));
  return out;
}

/** "14 min" / "45 s" for a step's remaining time. */
export function remaining(secs: number): string {
  return secs >= 60 ? `${Math.floor(secs / 60)} min` : `${Math.max(0, Math.floor(secs))} s`;
}
