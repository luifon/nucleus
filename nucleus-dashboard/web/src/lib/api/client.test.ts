// The page's requests after the unlock step was removed (ADR-052, ninth
// round): each request is sent once, and a refusal is an ordinary error.

import { afterEach, describe, expect, test, vi } from "vitest";
import { ApiError, jsonGet, jsonPost, textGet } from "./client";
import { startUsageRefresh } from "./usage";

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("every request is sent once", () => {
  test.each([401, 403, 409])("a %i is the caller's error, with the server's text", async (status) => {
    const fetchMock = vi.fn(async () => new Response(JSON.stringify({ error: `refused ${status}` }), { status }));
    vi.stubGlobal("fetch", fetchMock);
    for (const call of [
      () => jsonGet("/usage/api/status"),
      () => textGet("/diary/api/entry"),
      () => jsonPost("/api/home/attention", { title: "x" }),
      () => startUsageRefresh(),
    ]) {
      fetchMock.mockClear();
      const err = await call().then(
        () => null,
        (e: unknown) => e,
      );
      expect(err).toBeInstanceOf(ApiError);
      expect((err as ApiError).status).toBe(status);
      expect((err as ApiError).message).toBe(`refused ${status}`);
      expect(fetchMock).toHaveBeenCalledTimes(1);
    }
  });

  test("a success is returned as it came", async () => {
    const fetchMock = vi.fn(async () => new Response(JSON.stringify({ ok: true }), { status: 202 }));
    vi.stubGlobal("fetch", fetchMock);
    await expect(startUsageRefresh()).resolves.toEqual({ ok: true });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock.mock.calls[0]).toMatchObject(["/usage/api/refresh", { method: "POST" }]);
  });
});
