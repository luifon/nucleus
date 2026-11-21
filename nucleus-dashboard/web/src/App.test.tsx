// The sidebar's groups and the redirect of the page's pre-rename address.

import { describe, expect, test } from "vitest";
import { legacyWorkTarget, ROUTES, SIDEBAR_GROUPS } from "./App";

describe("sidebar", () => {
  test("three groups in order: daily, manage, observability", () => {
    expect(SIDEBAR_GROUPS).toEqual(["daily", "manage", "observability"]);
    const labels = (g: string) => ROUTES.filter((r) => r.group === g).map((r) => r.label);
    expect(labels("daily")).toEqual(["dashboard", "needs you", "chat", "work", "approvals", "documents", "news"]);
    expect(labels("manage")).toEqual(["reminders", "skills", "vault", "logins", "settings"]);
    expect(labels("observability")).toEqual(["agents", "tasks", "swarm", "node returns", "WhatsApp backlog", "diary", "usage"]);
  });
});

describe("old links", () => {
  test("/intake?item=n goes to /work?item=n", () => {
    expect(legacyWorkTarget("?item=7")).toBe("/work?run=7");
    expect(legacyWorkTarget("?item=7&status=open")).toBe("/work?run=7&status=open");
    expect(legacyWorkTarget("")).toBe("/work");
  });
});
