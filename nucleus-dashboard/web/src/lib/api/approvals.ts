// Approvals API — "ask me first" requests (ADR-040), served by
// nucleus-dashboard/api/src/handlers/approvals.rs under /approvals/api.
// Wire types are ts-rs-generated from the Rust structs (./generated/).
// Allow, Deny and revoking a rule need this browser's unlock (ADR-040 §6):
// without it the server answers 401/403 with `needs_confirmation: true`.

import { jsonGet, jsonPost, qs } from "./client";
import type { ApprovalRequest as ApprovalRequestWire } from "./generated/ApprovalRequest";
import type { ApprovalEvent } from "./generated/ApprovalEvent";
import type { ApprovalRule } from "./generated/ApprovalRule";
import type { DecideReq } from "./generated/DecideReq";
import type { UnlockReq } from "./generated/UnlockReq";
import type { UnlockStatus } from "./generated/UnlockStatus";
import type { RevokeRuleReq } from "./generated/RevokeRuleReq";

export type { ApprovalEvent } from "./generated/ApprovalEvent";
export type { ApprovalRule } from "./generated/ApprovalRule";
export type { UnlockStatus } from "./generated/UnlockStatus";

/** UI-layer narrowings of the request's text columns. */
export type ApprovalState = "pending" | "granted" | "used" | "denied" | "expired" | "ended" | "revoked";
export type ApprovalKind =
  | "email_send"
  | "mail_bulk"
  | "calendar_invite"
  | "form_submit"
  | "git_push"
  | "delete"
  | "reminder_command";
export type ApprovalRoute = "chat" | "background";

export type ApprovalRequest = Omit<ApprovalRequestWire, "state" | "kind" | "route"> & {
  state: ApprovalState;
  kind: ApprovalKind;
  route: ApprovalRoute;
};

export type ApprovalList = { requests: ApprovalRequest[]; open: number };
export type ApprovalDetail = { request: ApprovalRequest; events: ApprovalEvent[]; can_save_rule: boolean; redacted: boolean };

export const listApprovals = (all: boolean, signal?: AbortSignal) =>
  jsonGet<ApprovalList>(`/approvals/api/list${qs({ all })}`, signal);

export const getApproval = (id: number, signal?: AbortSignal) =>
  jsonGet<ApprovalDetail>(`/approvals/api/detail${qs({ id })}`, signal);

export const decideApproval = (req: DecideReq) => jsonPost<ApprovalRequest, DecideReq>("/approvals/api/decide", req);

export const listApprovalRules = (signal?: AbortSignal) => jsonGet<ApprovalRule[]>("/approvals/api/rules", signal);

export const revokeApprovalRule = (id: number) =>
  jsonPost<{ ok: boolean }, RevokeRuleReq>("/approvals/api/rules/revoke", { id });

export const getUnlockStatus = (signal?: AbortSignal) => jsonGet<UnlockStatus>("/approvals/api/unlock", signal);

// The gate's own routes are quiet (review DG-6): a refused code or passkey
// is shown where it was typed and is never sent again.
const quiet = { quietWhenLocked: true } as const;

export const unlockBrowser = (code: string) => jsonPost<UnlockStatus, UnlockReq>("/approvals/api/unlock", { code }, quiet);

export const lockBrowser = () => jsonPost<UnlockStatus, Record<string, never>>("/approvals/api/lock", {}, quiet);

/** Lock every device (class act): every device cookie is void; each device
 *  unlocks again to read. */
export const lockAllDevices = () => jsonPost<UnlockStatus, Record<string, never>>("/approvals/api/lock-devices", {});

// ── passkeys (ADR-040 §6) ────────────────────────────────────────────────
// The browser ceremony itself lives in lib/passkey.ts; these are the routes.

import type { AssertionResponse } from "./generated/AssertionResponse";
import type { CreationOptions } from "./generated/CreationOptions";
import type { PasskeyRegisterOptionsReq } from "./generated/PasskeyRegisterOptionsReq";
import type { PasskeyRegisterReq } from "./generated/PasskeyRegisterReq";
import type { PasskeyRegistered } from "./generated/PasskeyRegistered";
import type { RequestOptions } from "./generated/RequestOptions";

export type { AssertionResponse } from "./generated/AssertionResponse";
export type { CreationOptions } from "./generated/CreationOptions";
export type { RegistrationResponse } from "./generated/RegistrationResponse";
export type { RequestOptions } from "./generated/RequestOptions";
export type { PasskeyRegistered } from "./generated/PasskeyRegistered";

export const passkeyRequestOptions = () => jsonPost<RequestOptions, Record<string, never>>("/approvals/api/passkey/options", {}, quiet);

export const passkeyUnlock = (assertion: AssertionResponse) =>
  jsonPost<UnlockStatus, AssertionResponse>("/approvals/api/passkey/unlock", assertion, quiet);

export const passkeyCreationOptions = (code: string) =>
  jsonPost<CreationOptions, PasskeyRegisterOptionsReq>("/approvals/api/passkey/register/options", { code }, quiet);

export const passkeyRegister = (req: PasskeyRegisterReq) =>
  jsonPost<PasskeyRegistered, PasskeyRegisterReq>("/approvals/api/passkey/register", req, quiet);
