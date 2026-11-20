import { isLocked, requestUnlock } from "../gate";

// Shared HTTP client primitives. One pair (`jsonGet` / `jsonPost`) used
// by every per-domain api file under this directory.
//
// Keep this small and provider-agnostic. Domain-specific concerns
// (caching, retry, optimistic mutation) belong in the per-domain
// modules — push them down only when a real surface needs them, never
// pre-emptively.

/** Thrown by `jsonGet` / `jsonPost` on non-2xx responses. Carries the
 *  HTTP status so callers can branch (e.g. 503 → "subsystem not
 *  initialized" instead of generic error UI). */
export class ApiError extends Error {
  constructor(
    public readonly path: string,
    public readonly status: number,
    message: string,
  ) {
    super(message);
    this.name = "ApiError";
  }
}

async function readErrorMessage(res: Response, path: string): Promise<string> {
  // Backend conventionally returns `{ "error": "..." }` for known
  // failure modes. Fall back to the status text if the body isn't
  // shaped that way.
  try {
    const body = (await res.json()) as { error?: unknown };
    if (body && typeof body.error === "string") return body.error;
  } catch {
    /* not JSON — fall through */
  }
  return `${path} → ${res.status} ${res.statusText}`;
}

// All three helpers take an optional AbortSignal (ADR-020): `useFetch`
// threads its per-effect controller through, so unmount/refetch actually
// cancels the network request + JSON parse instead of just ignoring the
// result. Domain fetchers adopt the trailing param incrementally.
export async function jsonGet<T>(path: string, signal?: AbortSignal): Promise<T> {
  const res = await fetch(path, { signal });
  if (!res.ok) {
    throw new ApiError(path, res.status, await readErrorMessage(res, path));
  }
  return res.json() as Promise<T>;
}

/** Options of a state-changing request. */
export type WriteOptions = {
  signal?: AbortSignal;
  /** A locked gate gives the error at once instead of the unlock step (the
   *  "page viewed" stamp and the news click record, which the page sends
   *  without the operator asking for them). */
  quietWhenLocked?: boolean;
};

/** A state-changing request: every such route requires the operator gate
 *  (`lib/gate.ts`). A 401 opens the unlock step and, after the unlock, the
 *  request is sent once more. */
async function write<T>(path: string, init: RequestInit, opts: WriteOptions): Promise<T> {
  for (let attempt = 0; ; attempt++) {
    const res = await fetch(path, { ...init, signal: opts.signal });
    if (res.ok) return res.json() as Promise<T>;
    const err = new ApiError(path, res.status, await readErrorMessage(res, path));
    if (attempt > 0 || opts.quietWhenLocked || !isLocked(res.status)) throw err;
    if (!(await requestUnlock())) throw err;
  }
}

export async function jsonPost<T, B>(path: string, body: B, signal?: AbortSignal | WriteOptions): Promise<T> {
  const opts: WriteOptions = signal instanceof AbortSignal || signal === undefined ? { signal } : signal;
  return write<T>(path, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) }, opts);
}

export async function jsonDelete<T>(path: string, signal?: AbortSignal): Promise<T> {
  return write<T>(path, { method: "DELETE" }, { signal });
}

/** URL-search-params builder with omit-undefined semantics. Most
 *  list endpoints take optional filters; this saves every domain
 *  module from re-implementing the same null check. */
export function qs(params: Record<string, string | number | boolean | undefined>): string {
  const sp = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) {
    if (v !== undefined) sp.set(k, String(v));
  }
  const s = sp.toString();
  return s ? `?${s}` : "";
}
