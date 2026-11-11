// What needs you (ADR-046) — the code-built list of everything that waits
// on the operator, served read-only by
// nucleus-dashboard/api/src/handlers/needs_you.rs under /needs-you/api.
// Wire types are ts-rs-generated from nucleus_core::needs_you (./generated/).

import { jsonGet } from "./client";
import type { NeedsYouList } from "./generated/NeedsYouList";

export type { NeedsYouList } from "./generated/NeedsYouList";
export type { NeedsYouLine } from "./generated/NeedsYouLine";
export type { NeedsYouKind } from "./generated/NeedsYouKind";

export const getNeedsYou = (signal?: AbortSignal) => jsonGet<NeedsYouList>("/needs-you/api/list", signal);
