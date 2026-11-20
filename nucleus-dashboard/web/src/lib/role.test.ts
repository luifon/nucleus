import { describe, expect, test, vi } from "vitest";
import { setNodeRole, workerRefusal } from "./role";

describe("the dashboard on a worker (ADR-049 S7, D-S7.1)", () => {
  const worker = { role: "worker", primary: "node-b", primary_url: "https://node-b.example.invalid" };

  test("an action is refused before any request, with the code-owned text naming the primary", async () => {
    const { jsonPost, ApiError } = await import("./api/client");
    const fetchMock = vi.fn(async () => new Response("{}", { status: 200 }));
    vi.stubGlobal("fetch", fetchMock);
    setNodeRole(worker);
    const e = (await jsonPost("/work/api/reply", { id: 1 }).catch((x: unknown) => x)) as InstanceType<typeof ApiError>;
    expect(e).toBeInstanceOf(ApiError);
    expect(e.status).toBe(409);
    expect(e.message).toBe("this dashboard is on a worker: act on the primary node-b (https://node-b.example.invalid)");
    expect(fetchMock).not.toHaveBeenCalled();
    // Reads and the gate's own unlock still go out.
    expect(workerRefusal("/work/api/list", "GET")).toBeNull();
    expect(workerRefusal("/approvals/api/unlock", "POST")).toBeNull();
    // On the primary (or with no swarm) nothing is refused here.
    setNodeRole({ role: "primary", primary: null, primary_url: null });
    expect(workerRefusal("/work/api/reply", "POST")).toBeNull();
    setNodeRole(null);
    vi.unstubAllGlobals();
  });
});
