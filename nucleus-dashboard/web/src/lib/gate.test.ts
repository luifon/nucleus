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

describe("dashboard access (ruled 2026-11-20): every request through one function", () => {
  const locked = () => new Response(JSON.stringify({ error: "locked", needs_confirmation: true }), { status: 401 });
  const ok = (body: unknown) => new Response(JSON.stringify(body), { status: 200 });

  async function withUnlockAnswer<T>(answer: boolean, f: () => Promise<T>): Promise<{ result: PromiseSettledResult<T>; asked: number }> {
    let asked = 0;
    const off = subscribeUnlock((o) => {
      if (o) {
        asked++;
        queueMicrotask(() => finishUnlock(answer));
      }
    });
    const [result] = await Promise.allSettled([f()]);
    off();
    return { result, asked };
  }

  test("review DG-5: the skills actions and the chat delete open the unlock step and are sent once more", async () => {
    const { vi } = await import("vitest");
    const api = await import("./api");
    for (const [name, call, body] of [
      ["move", () => api.moveSkill({ path: "/p", name: "x" } as never), { ok: true }],
      ["accept", () => api.acceptSuggestion(1, "h"), { ok: true }],
      ["delete chat", () => api.deleteChat("c1"), { ok: true, deleted: "c1" }],
    ] as const) {
      const replies = [locked(), ok(body)];
      const fetchMock = vi.fn(async () => replies.shift()!);
      vi.stubGlobal("fetch", fetchMock);
      const { result, asked } = await withUnlockAnswer(true, call as () => Promise<unknown>);
      expect(result.status, name).toBe("fulfilled");
      expect(asked, name).toBe(1);
      expect(fetchMock, name).toHaveBeenCalledTimes(2);
    }
    vi.unstubAllGlobals();
  });

  test("review DG-6: a refused code, passkey or broker unlock is shown at once and sent only once", async () => {
    const { vi } = await import("vitest");
    const api = await import("./api");
    for (const [name, call] of [
      ["code", () => api.unlockBrowser("000000")],
      ["passkey", () => api.passkeyUnlock({} as never)],
      ["broker", () => api.unlockBroker("wrong")],
    ] as const) {
      const fetchMock = vi.fn(async () => new Response(JSON.stringify({ error: "the code is not valid" }), { status: 401 }));
      vi.stubGlobal("fetch", fetchMock);
      const { result, asked } = await withUnlockAnswer(true, call as () => Promise<unknown>);
      expect(result.status, name).toBe("rejected");
      expect(((result as PromiseRejectedResult).reason as Error).message, name).toBe("the code is not valid");
      expect(asked, name).toBe(0);
      expect(fetchMock, name).toHaveBeenCalledTimes(1);
    }
    vi.unstubAllGlobals();
  });

  test("a read refused without the device cookie opens the unlock step and is read once more", async () => {
    const { vi } = await import("vitest");
    const { jsonGet, textGet, ApiError } = await import("./api/client");
    let replies = [locked(), ok([1])];
    vi.stubGlobal("fetch", vi.fn(async () => replies.shift()!));
    expect((await withUnlockAnswer(true, () => jsonGet("/work/api/list"))).result).toEqual({ status: "fulfilled", value: [1] });
    replies = [locked(), new Response("note", { status: 200 })];
    expect((await withUnlockAnswer(true, () => textGet("/vault/api/file?path=a.md"))).result).toEqual({ status: "fulfilled", value: "note" });
    // Cancelled: the read's own error.
    replies = [locked()];
    const { result } = await withUnlockAnswer(false, () => jsonGet("/work/api/list"));
    expect(result.status).toBe("rejected");
    expect((result as PromiseRejectedResult).reason).toBeInstanceOf(ApiError);
    vi.unstubAllGlobals();
  });
});
