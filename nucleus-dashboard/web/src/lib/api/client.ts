import { isLocked, requestUnlock } from "../gate";
import { workerRefusal } from "../role";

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

/** Options of a request. */
export type WriteOptions = {
  signal?: AbortSignal;
  /** A refusal gives the error at once instead of the unlock step: the
   *  gate's own routes (a wrong code is shown and sent once, review DG-6),
   *  the login broker's unlock (it carries the master password), and the
   *  "page viewed" stamp and the news click record, which the page sends
   *  without the operator asking for them. */
  quietWhenLocked?: boolean;
};

/** Every request of the page goes through this function (dashboard access,
 *  ruled 2026-11-20). A 401 (a read route without this device's device
 *  cookie, an act route without the short unlock) opens the unlock step
 *  (`lib/gate.ts`) and, after the unlock, the request is sent once more.
 *  Returns the last response, ok or not; the caller reads it. */
export async function send(path: string, init: RequestInit, opts: WriteOptions = {}): Promise<Response> {
  // ADR-049 S7: on a worker an action is refused here, before a request.
  const refused = workerRefusal(path, init.method ?? "GET");
  if (refused) {
    return new Response(JSON.stringify({ error: refused, worker: true }), { status: 409, headers: { "Content-Type": "application/json" } });
  }
  const res = await fetch(path, { ...init, signal: opts.signal });
  if (res.ok || opts.quietWhenLocked || !isLocked(res.status)) return res;
  if (!(await requestUnlock())) return res;
  return fetch(path, { ...init, signal: opts.signal });
}

// All helpers take an optional AbortSignal (ADR-020): `useFetch` threads its
// per-effect controller through, so unmount/refetch actually cancels the
// network request + JSON parse instead of just ignoring the result.
export async function jsonGet<T>(path: string, signal?: AbortSignal): Promise<T> {
  const res = await send(path, {}, { signal });
  if (!res.ok) {
    throw new ApiError(path, res.status, await readErrorMessage(res, path));
  }
  return res.json() as Promise<T>;
}

/** A read route that answers plain text (a vault note, a diary entry, a
 *  skill's SKILL.md). */
export async function textGet(path: string, signal?: AbortSignal): Promise<string> {
  const res = await send(path, {}, { signal });
  if (!res.ok) {
    throw new ApiError(path, res.status, await readErrorMessage(res, path));
  }
  return res.text();
}

/** A state-changing request (class act): through `send`. */
async function write<T>(path: string, init: RequestInit, opts: WriteOptions): Promise<T> {
  const res = await send(path, init, opts);
  if (res.ok) return res.json() as Promise<T>;
  throw new ApiError(path, res.status, await readErrorMessage(res, path));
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
