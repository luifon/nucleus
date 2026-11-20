import { describe, expect, test } from "vitest";
import { finishUnlock, requestUnlock, subscribeUnlock } from "./gate";

describe("the unlock step (review C12-02, the operator gate on every state-changing route)", () => {
  test("requests share one step; an unlock resolves them all; a cancel resolves false", async () => {
    const seen: boolean[] = [];
    const off = subscribeUnlock((open) => seen.push(open));
    const a = requestUnlock();
    const b = requestUnlock();
    finishUnlock(true);
    expect(await a).toBe(true);
    expect(await b).toBe(true);
    const c = requestUnlock();
    finishUnlock(false);
    expect(await c).toBe(false);
    off();
    expect(seen).toEqual([false, true, true, false, true, false]);
  });
});

describe("a state-changing request and the locked gate", () => {
  test("a 401 opens the unlock step and the request is sent once more after the unlock", async () => {
    const { vi } = await import("vitest");
    const { jsonPost, ApiError } = await import("./api/client");
    const replies = [new Response(JSON.stringify({ error: "locked" }), { status: 401 }), new Response(JSON.stringify({ ok: true }), { status: 200 })];
    const fetchMock = vi.fn(async () => replies.shift()!);
    vi.stubGlobal("fetch", fetchMock);
    const opened: boolean[] = [];
    const off = subscribeUnlock((o) => {
      opened.push(o);
      if (o) queueMicrotask(() => finishUnlock(true));
    });
    await expect(jsonPost("/work/api/approve-plan", { id: 1 })).resolves.toEqual({ ok: true });
    expect(fetchMock).toHaveBeenCalledTimes(2);
    off();
    // Cancelled: the original error.
    vi.stubGlobal("fetch", vi.fn(async () => new Response(JSON.stringify({ error: "locked" }), { status: 401 })));
    const off2 = subscribeUnlock((o) => {
      if (o) queueMicrotask(() => finishUnlock(false));
    });
    await expect(jsonPost("/work/api/release", { id: 1 })).rejects.toBeInstanceOf(ApiError);
    off2();
    // Quiet: no unlock step at all.
    let asked = false;
    const off3 = subscribeUnlock((o) => {
      if (o) asked = true;
    });
    await expect(jsonPost("/work/api/viewed", { id: 1 }, { quietWhenLocked: true })).rejects.toBeInstanceOf(ApiError);
    expect(asked).toBe(false);
    off3();
    vi.unstubAllGlobals();
  });
});
