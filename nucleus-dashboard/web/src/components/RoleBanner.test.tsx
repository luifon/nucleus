// Static markup (no DOM test environment): the banner of a worker names the
// primary and links to its dashboard; on the primary there is none.

import { describe, expect, it } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import RoleBanner from "./RoleBanner";
import { setNodeRole } from "@/lib/role";

describe("the role banner (ADR-049 S7)", () => {
  it("names the primary on a worker and is absent on the primary", () => {
    setNodeRole({ role: "worker", primary: "node-b", primary_url: "https://node-b.example.invalid" });
    const html = renderToStaticMarkup(<RoleBanner />);
    expect(html).toContain("This node is a worker: the dashboard is read-only here.");
    expect(html).toContain('href="https://node-b.example.invalid"');
    expect(html).toContain("node-b");
    setNodeRole({ role: "primary", primary: null, primary_url: null });
    expect(renderToStaticMarkup(<RoleBanner />)).toBe("");
    setNodeRole(null);
  });
});
