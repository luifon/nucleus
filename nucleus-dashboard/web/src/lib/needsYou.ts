// Pure helpers of the "what needs you" page (ADR-046). The lines and their
// recommendations are code-written by the API; this file only groups,
// labels and counts them.

import type { NeedsYouKind, NeedsYouLine, NeedsYouList } from "./api/needsYou";

/** Kind order and labels, as the Rust builder sorts and labels lines. */
export const KINDS: readonly { kind: NeedsYouKind; label: string }[] = [
  { kind: "approval_request", label: "approval requests" },
  { kind: "login_step", label: "login steps" },
  { kind: "session_start", label: "sessions that do not start" },
  { kind: "work_item", label: "work items" },
  { kind: "session_question", label: "questions from sessions" },
  { kind: "skill_suggestion", label: "skill suggestions" },
  { kind: "knowledge_suggestion", label: "knowledge suggestions" },
  { kind: "agent_review", label: "agent reviews" },
  { kind: "auto_edit", label: "automatic edits" },
  { kind: "vault_conflict", label: "vault conflicts" },
  { kind: "backup", label: "off-site backup" },
  { kind: "reminder_authorization", label: "reminder command authorizations" },
  { kind: "failed_fire", label: "failed reminder fires" },
  { kind: "job_application", label: "job applications" },
  { kind: "model", label: "models" },
  { kind: "model_pin", label: "model pins to review" },
  { kind: "model_fallback", label: "levels on their fallback" },
  { kind: "swarm", label: "swarm" },
  { kind: "swarm_return", label: "node returns" },
  { kind: "learner_skipped", label: "skipped learner windows" },
  { kind: "unowned_transcripts", label: "session transcripts" },
];

export type KindGroup = { kind: NeedsYouKind; label: string; lines: NeedsYouLine[] };

/** The lines grouped by kind, in [`KINDS`] order; empty groups left out.
 *  A kind this build does not know yet goes last, under its own name. */
export function groupByKind(lines: readonly NeedsYouLine[]): KindGroup[] {
  const known = new Set(KINDS.map((k) => k.kind));
  const groups: KindGroup[] = KINDS.map((k) => ({ ...k, lines: lines.filter((l) => l.kind === k.kind) }));
  const unknown = [...new Set(lines.map((l) => l.kind).filter((k) => !known.has(k)))];
  for (const kind of unknown) {
    groups.push({ kind, label: String(kind).replace(/_/g, " "), lines: lines.filter((l) => l.kind === kind) });
  }
  return groups.filter((g) => g.lines.length > 0);
}

/** Items that wait (unreadable sources are not items). */
export function waitingCount(list: NeedsYouList | null | undefined): number {
  return list?.lines.length ?? 0;
}

/** The badge text: none at zero, "99+" above 99. */
export function badgeText(n: number): string | null {
  if (n <= 0) return null;
  return n > 99 ? "99+" : String(n);
}

/** A line's route as an in-app path: only a same-origin absolute path is
 *  followed; anything else lands on the view itself. */
export function safeRoute(route: string): string {
  return route.startsWith("/") && !route.startsWith("//") && !route.includes("\\") ? route : "/needs-you";
}
