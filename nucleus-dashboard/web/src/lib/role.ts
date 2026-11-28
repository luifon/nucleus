// ADR-049 S7 (ruling D-S7.1): the dashboard runs on every node. On a worker
// its local data is read-only. Home attention writes may be forwarded to
// the primary. The server refuses other actions on workers.

import type { NodeRoleView } from "./api/generated/NodeRoleView";

export type { NodeRoleView };

let current: NodeRoleView | null = null;
const listeners = new Set<(r: NodeRoleView | null) => void>();

/** The role last read (`/api/role`); null before the first read. */
export function nodeRole(): NodeRoleView | null {
  return current;
}

/** Record a role read and tell the listeners. */
export function setNodeRole(r: NodeRoleView | null): void {
  current = r;
  for (const l of listeners) l(r);
}

/** Follow the role. Returns the unsubscribe. */
export function subscribeRole(l: (r: NodeRoleView | null) => void): () => void {
  listeners.add(l);
  l(current);
  return () => listeners.delete(l);
}

/** The code-owned refusal of an action on a worker (as the server's). */
export function workerRefusalText(r: NodeRoleView): string {
  if (r.primary && r.primary_url) return `this dashboard is on a worker: act on the primary ${r.primary} (${r.primary_url})`;
  if (r.primary) return `this dashboard is on a worker: act on the primary ${r.primary}`;
  return "this dashboard is on a worker and the decider names no primary now: no action can be taken";
}

/** The gate's own routes stay usable on a worker (unlocking reads there). */
const GATE_OWN = ["/approvals/api/unlock", "/approvals/api/lock", "/approvals/api/passkey/"];

/** The refusal of a request on a worker, or null when it may be sent. */
export function workerRefusal(path: string, method: string): string | null {
  const r = current;
  if (!r || r.role !== "worker" || method.toUpperCase() === "GET") return null;
  if (GATE_OWN.some((p) => path === p || path.startsWith(p))) return null;
  if (method.toUpperCase() === "POST" && /^\/api\/home\/attention(?:\/[^/]+)?$/.test(path)) return null;
  return workerRefusalText(r);
}
