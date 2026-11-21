import { jsonGet, jsonPost } from "./client";
import type { ReturnBoard } from "./generated/ReturnBoard";
import type { ReturnDecisionReq } from "./generated/ReturnDecisionReq";
import type { ReturnUndoReq } from "./generated/ReturnUndoReq";
export const getReturnBoard = (signal?: AbortSignal) => jsonGet<ReturnBoard>("/swarm/api/returns", signal);
export const decideReturn = (body: ReturnDecisionReq) => jsonPost("/swarm/api/returns/decide", body);
export const undoReturn = (body: ReturnUndoReq) => jsonPost("/swarm/api/returns/undo", body);

import type { WhatsAppBacklogRow } from "./generated/WhatsAppBacklogRow";
export const getWhatsAppBacklog = (signal?: AbortSignal) => jsonGet<WhatsAppBacklogRow[]>("/swarm/api/whatsapp-backlog", signal);

import type { SwarmSnapshot } from "./generated/SwarmSnapshot";
import type { PushKey } from "./generated/PushKey";
import type { PushSubscriptionReq } from "./generated/PushSubscriptionReq";
export const getSwarm = (signal?:AbortSignal)=>jsonGet<SwarmSnapshot>("/swarm/api/status",signal);
export const preparePush = ()=>jsonPost<PushKey, Record<string, never>>("/swarm/api/push/key",{});
export const storePush = (q:PushSubscriptionReq)=>jsonPost("/swarm/api/push-subscription",q);

import type {ApprovalsReviewedReq} from "./generated/ApprovalsReviewedReq";
export const reviewedApprovals=(q:ApprovalsReviewedReq)=>jsonPost("/swarm/api/approvals-reviewed",q);
