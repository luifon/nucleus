import { jsonGet, jsonPost } from "./client";
import type { ReturnBoard } from "./generated/ReturnBoard";
import type { ReturnDecisionReq } from "./generated/ReturnDecisionReq";
import type { ReturnUndoReq } from "./generated/ReturnUndoReq";
export const getReturnBoard = (signal?: AbortSignal) => jsonGet<ReturnBoard>("/swarm/api/returns", signal);
export const decideReturn = (body: ReturnDecisionReq) => jsonPost("/swarm/api/returns/decide", body);
export const undoReturn = (body: ReturnUndoReq) => jsonPost("/swarm/api/returns/undo", body);
