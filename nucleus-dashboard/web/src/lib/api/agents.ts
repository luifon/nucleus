// Agents API — the ADR-016 front door. Mirrors
// nucleus-dashboard/api/src/handlers/agents.rs.
// Wire types are ts-rs-generated from the Rust structs (./generated/).

import { jsonGet, jsonPost, qs } from "./client";
import type { AgentView as AgentViewWire } from "./generated/AgentView";
import type { ProfileView } from "./generated/ProfileView";
import type { KnowledgeSuggestion } from "./generated/KnowledgeSuggestion";
import type { KnowledgeReview } from "./generated/KnowledgeReview";
import type { KnowledgeAccepted } from "./generated/KnowledgeAccepted";
import type { KnowledgeAcceptReq } from "./generated/KnowledgeAcceptReq";
import type { KnowledgeRejectReq } from "./generated/KnowledgeRejectReq";
import type { RunRow } from "./generated/RunRow";
import type { LogResponse as AgentLog } from "./generated/LogResponse";

export type { AgentClass } from "./generated/AgentClass";
export type { Launch } from "./generated/Launch";
export type { Capability } from "./generated/Capability";
export type { RunRow } from "./generated/RunRow";
export type { LogResponse as AgentLog } from "./generated/LogResponse";

/** UI-layer refinement: the wire shape (generated AgentView) carries
 *  `status: string`; this union narrows it to the values the handler
 *  actually emits. Not a Rust enum, so it stays hand-written here. */
export type AgentStatus =
  | "running"
  | "idle"
  | "errored"
  | "hosted"
  | "stopped"
  | "unknown";

/** Wire shape is generated; `status` narrowing is a UI-layer refinement. */
export type AgentView = Omit<AgentViewWire, "status"> & {
  status: AgentStatus;
};

export const listAgents = () => jsonGet<AgentView[]>("/agents/api/list");

export const listRuns = (agent: string) =>
  jsonGet<RunRow[]>(`/agents/api/runs${qs({ agent })}`);

export const getAgentLog = (agent: string) =>
  jsonGet<AgentLog>(`/agents/api/log${qs({ agent })}`);

// ── ADR-042: profiles, track record, knowledge suggestions ──────────────

export type { ProfileView } from "./generated/ProfileView";
export type { Profile } from "./generated/Profile";
export type { ProfileKind } from "./generated/ProfileKind";
export type { TrackRecord } from "./generated/TrackRecord";
export type { ReviewItem } from "./generated/ReviewItem";
export type { Recommendation } from "./generated/Recommendation";
export type { KnowledgeSuggestion } from "./generated/KnowledgeSuggestion";
export type { KnowledgeReview } from "./generated/KnowledgeReview";

export const listProfiles = () => jsonGet<ProfileView[]>("/agents/api/profiles");

export const listKnowledge = () => jsonGet<KnowledgeSuggestion[]>("/agents/api/knowledge");

export const getKnowledge = (id: number) =>
  jsonGet<KnowledgeReview>(`/agents/api/knowledge/detail${qs({ id: String(id) })}`);

export const rejectKnowledge = (id: number, reason: string | null) =>
  jsonPost<KnowledgeReview, KnowledgeRejectReq>("/agents/api/knowledge/reject", { id, reason });

/** Needs ADR-040's operator confirmation (a browser unlocked on the operator access page). */
export const acceptKnowledge = (id: number, draft_hash: string) =>
  jsonPost<KnowledgeAccepted, KnowledgeAcceptReq>("/agents/api/knowledge/accept", { id, draft_hash });

// ADR-042 §6 automatic edits, newest first (the ADR-046 link
// `/agents?auto_edit=N` points into this list).
import type { AutoEdit } from "./generated/AutoEdit";
export type { AutoEdit } from "./generated/AutoEdit";

export const listAutoEdits = () => jsonGet<AutoEdit[]>("/agents/api/auto-edits");
