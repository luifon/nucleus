import { describe, expect, it } from "vitest";
import { count, cost, kindCells, knowledgeSize, sortProfiles } from "./profiles";
import type { ProfileView, TrackRecord } from "@/lib/api/agents";

const track = (over: Partial<TrackRecord>): TrackRecord => ({
  name: "x",
  kind: "engineer",
  agent_label: "engineer-x",
  sessions_30d: null,
  cost_30d_usd: null,
  last_use: null,
  items: null,
  items_30d: null,
  merged: null,
  not_merged: null,
  failed: null,
  tests_passed: null,
  tests_failed: null,
  refinement_rounds: null,
  reverted_prs: null,
  tasks_done: null,
  tasks_failed: null,
  approvals_denied: null,
  corrections: null,
  turns: null,
  failed_turns: null,
  warning_notes: null,
  worklog_entries: null,
  knowledge_accepted: null,
  knowledge_rejected: null,
  knowledge_reverted: null,
  knowledge_chars: null,
  knowledge_limit: 12000,
  not_counted: [],
  ...over,
});

const view = (name: string, kind: "venue" | "engineer" | "area"): ProfileView => ({
  profile: { name, kind, source: "registry", agent_label: name, description: null, skills: [], permission: null, workdir: null, engineer: null, allowed: [], services: [] },
  track: track({ name, kind }),
  review: null,
  pending_knowledge: null,
});

describe("profiles", () => {
  it("orders venues, engineers, areas, then by name", () => {
    const out = sortProfiles([view("b", "area"), view("z", "engineer"), view("a", "engineer"), view("w", "venue")]);
    expect(out.map((v) => v.profile.name)).toEqual(["w", "a", "z", "b"]);
  });

  it("shows an uncounted number as a dash, never 0", () => {
    expect(count(null)).toBe("–");
    expect(count(0)).toBe("0");
    expect(cost(null)).toBe("–");
    expect(cost(1.5)).toBe("$1.50");
  });

  it("formats the knowledge size against its limit", () => {
    expect(knowledgeSize(track({ knowledge_chars: 4100 }))).toBe("4.1k / 12k");
    expect(knowledgeSize(track({}))).toBe("–");
  });

  it("picks the counters of each kind", () => {
    expect(kindCells(track({ merged: 2 })).find(([l]) => l === "merged")?.[1]).toBe("2");
    expect(kindCells(track({ kind: "venue", turns: 9 }))[0]).toEqual(["turns 30d", "9"]);
    expect(kindCells(track({ kind: "area", tasks_done: 1 }))[0]).toEqual(["tasks done", "1"]);
  });
});
