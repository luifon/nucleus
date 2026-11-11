// Pure helpers for the agent profiles on the agents page (ADR-042): the
// order of the profile list and the cells of the track-record table. The
// numbers come from the server (nucleus_core::agents::track_record); a
// counter the server could not count is null and shown as "–", never 0.

import type { ProfileKind, ProfileView, TrackRecord } from "@/lib/api/agents";

const KIND_ORDER: Record<ProfileKind, number> = { venue: 0, engineer: 1, area: 2 };

/** Venues, then engineers, then areas; by name inside a kind. */
export function sortProfiles(list: ProfileView[]): ProfileView[] {
  return [...list].sort(
    (a, b) =>
      KIND_ORDER[a.profile.kind] - KIND_ORDER[b.profile.kind] || a.profile.name.localeCompare(b.profile.name),
  );
}

/** A counter: "–" when the server could not count it. */
export function count(n: number | null): string {
  return n === null ? "–" : String(n);
}

/** The estimated cost of the last 30 days (ADR-034 estimates). */
export function cost(usd: number | null): string {
  return usd === null ? "–" : `$${usd.toFixed(2)}`;
}

/** The knowledge file's size against its limit, e.g. "4.1k / 12k". */
export function knowledgeSize(t: TrackRecord): string {
  if (t.knowledge_chars === null) return "–";
  const k = (n: number) => (n >= 1000 ? `${(n / 1000).toFixed(n % 1000 === 0 ? 0 : 1)}k` : String(n));
  return `${k(t.knowledge_chars)} / ${k(t.knowledge_limit)}`;
}

/** The kind-specific counters of a row, as label/value pairs. */
export function kindCells(t: TrackRecord): [string, string][] {
  switch (t.kind) {
    case "engineer":
      return [
        ["items", count(t.items)],
        ["merged", count(t.merged)],
        ["not merged", count(t.not_merged)],
        ["tests ok/fail", `${count(t.tests_passed)}/${count(t.tests_failed)}`],
        ["refinements", count(t.refinement_rounds)],
      ];
    case "area":
      return [
        ["tasks done", count(t.tasks_done)],
        ["tasks failed", count(t.tasks_failed)],
        ["work log", count(t.worklog_entries)],
      ];
    case "venue":
      return [
        ["turns 30d", count(t.turns)],
        ["failed", count(t.failed_turns)],
        ["warning notes", count(t.warning_notes)],
      ];
    default:
      return [];
  }
}
