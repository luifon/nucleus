// Login broker API (ADR-045), served by
// nucleus-dashboard/api/src/handlers/broker.rs under /broker/api. Wire
// types are ts-rs-generated from the Rust structs (./generated/).
//
// Everything but `getBrokerState` needs this browser's operator
// confirmation (ADR-040 §6, the same unlock as the operator access page) and is
// refused from an agent session. The master password goes out once, in the
// unlock request body, and is not kept by this module.

import { jsonGet, jsonPost, qs } from "./client";
import type { BrokerView } from "./generated/BrokerView";
import type { BrokerUnlockReq } from "./generated/BrokerUnlockReq";
import type { LoginStep } from "./generated/LoginStep";
import type { LiveFrameResp } from "./generated/LiveFrameResp";
import type { LiveInputReq } from "./generated/LiveInputReq";

export type { BrokerView } from "./generated/BrokerView";
export type { LoginStep } from "./generated/LoginStep";
export type { LiveFrame } from "./generated/LiveFrame";
export type { LiveInputEvent } from "./generated/LiveInputEvent";

export const getBrokerState = (signal?: AbortSignal) => jsonGet<BrokerView>("/broker/api/state", signal);

/** Quiet (review DG-6): the master password is never sent a second time by
 *  the unlock step; a locked browser gets the error and unlocks first. */
export const unlockBroker = (master: string) =>
  jsonPost<BrokerView, BrokerUnlockReq>("/broker/api/unlock", { master }, { quietWhenLocked: true });

export const lockBroker = () => jsonPost<BrokerView, Record<string, never>>("/broker/api/lock", {});

export const listLoginSteps = (signal?: AbortSignal) => jsonGet<LoginStep[]>("/broker/api/steps", signal);

export const getLiveFrame = (step: string, after: number, signal?: AbortSignal) =>
  jsonGet<LiveFrameResp>(`/broker/api/live-view/${encodeURIComponent(step)}/frame${qs({ after })}`, signal);

export const sendLiveInput = (step: string, req: LiveInputReq) =>
  jsonPost<{ ok: boolean }, LiveInputReq>(`/broker/api/live-view/${encodeURIComponent(step)}/input`, req);
