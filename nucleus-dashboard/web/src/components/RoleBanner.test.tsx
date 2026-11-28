// Static markup (no DOM test environment): the banner of a worker names the
// primary and links to its dashboard; on the primary there is none.

import { describe, expect, it } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import RoleBanner from "./RoleBanner";
import { setNodeRole, workerRefusal } from "@/lib/role";

describe("the role banner (ADR-049 S7)", () => {
  it("names the primary on a worker and is absent on the primary", () => {
    setNodeRole({ role: "worker", primary: "node-b", primary_url: "https://node-b.example.invalid" });
    const html = renderToStaticMarkup(<RoleBanner />);
    expect(html).toContain("This node is a worker. Home sends attention changes to the primary.");
    expect(html).toContain('href="https://node-b.example.invalid"');
    expect(html).toContain("node-b");
    expect(workerRefusal("/api/home/attention", "POST")).toBeNull();
    expect(workerRefusal("/api/home/attention/sample-id", "POST")).toBeNull();
    expect(workerRefusal("/api/home/attention/sample-id/history", "POST")).toContain("act on the primary");
    expect(workerRefusal("/work/api/reply", "POST")).toContain("act on the primary");
    setNodeRole({ role: "primary", primary: null, primary_url: null });
    expect(renderToStaticMarkup(<RoleBanner />)).toBe("");
    setNodeRole(null);
  });
});
