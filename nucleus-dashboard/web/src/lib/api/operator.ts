import { jsonGet, jsonPost } from "./client";
import type { UnlockReq } from "./generated/UnlockReq";
import type { UnlockStatus } from "./generated/UnlockStatus";

export type { UnlockStatus } from "./generated/UnlockStatus";

export const getUnlockStatus = (signal?: AbortSignal) => jsonGet<UnlockStatus>("/operator/api/unlock", signal);

// The gate's own routes are quiet (review DG-6): a refused code or passkey
// is shown where it was typed and is never sent again.
const quiet = { quietWhenLocked: true } as const;

export const unlockBrowser = (code: string) => jsonPost<UnlockStatus, UnlockReq>("/operator/api/unlock", { code }, quiet);

export const lockBrowser = () => jsonPost<UnlockStatus, Record<string, never>>("/operator/api/lock", {}, quiet);

/** Lock every device (class act): every device cookie is void; each device
 *  unlocks again to read. */
export const lockAllDevices = () => jsonPost<UnlockStatus, Record<string, never>>("/operator/api/lock-devices", {});

// ── passkeys ────────────────────────────────────────────────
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

export const passkeyRequestOptions = () => jsonPost<RequestOptions, Record<string, never>>("/operator/api/passkey/options", {}, quiet);

export const passkeyUnlock = (assertion: AssertionResponse) =>
  jsonPost<UnlockStatus, AssertionResponse>("/operator/api/passkey/unlock", assertion, quiet);

export const passkeyCreationOptions = (code: string) =>
  jsonPost<CreationOptions, PasskeyRegisterOptionsReq>("/operator/api/passkey/register/options", { code }, quiet);

export const passkeyRegister = (req: PasskeyRegisterReq) =>
  jsonPost<PasskeyRegistered, PasskeyRegisterReq>("/operator/api/passkey/register", req, quiet);
