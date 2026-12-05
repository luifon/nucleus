// The sidebar's groups and the redirect of the page's pre-rename address.

import { readFileSync } from "node:fs";
import { renderToStaticMarkup } from "react-dom/server";
import { MemoryRouter } from "react-router-dom";
import { describe, expect, test } from "vitest";
import App, { legacyWorkTarget, ROUTES, SIDEBAR_GROUPS } from "./App";

describe("sidebar", () => {
  test("three groups in order: daily, manage, observability", () => {
    expect(SIDEBAR_GROUPS).toEqual(["daily", "manage", "observability"]);
    const labels = (g: string) => ROUTES.filter((r) => r.group === g).map((r) => r.label);
    expect(labels("daily")).toEqual(["home", "needs you", "chat", "work", "operator access", "documents", "news"]);
    expect(labels("manage")).toEqual(["reminders", "skills", "vault", "logins", "settings"]);
    expect(labels("observability")).toEqual(["status", "agents", "tasks", "swarm", "node returns", "WhatsApp backlog", "diary", "usage"]);
  });

  test("home and system status have separate routes", () => {
    expect(ROUTES.find((route) => route.label === "home")?.path).toBe("/");
    expect(ROUTES.find((route) => route.label === "status")?.path).toBe("/status");
  });
});

describe("registered screens", () => {
  test.each([["/", "Loading home"], ["/status", ">status</h1>"]])("%s renders its own surface", (path, marker) => {
    const rendered = renderToStaticMarkup(<MemoryRouter initialEntries={[path]}><App /></MemoryRouter>);
    expect(rendered).toContain(marker);
  });
});

test("current status documentation points to the status route", () => {
  for (const path of [
    "../../api/src/handlers/dashboard.rs",
    "./components/Tile.tsx",
    "./components/dashboard/AgentsHealthTile.tsx",
    "../../../docs/ADR-016-agent-registry-and-log-capture.md",
  ]) {
    const source = readFileSync(new URL(path, import.meta.url), "utf8");
    expect(source, path).toContain("/status");
    expect(source, path).not.toMatch(/on the \/ landing|on `\/`|the `\/` landing/);
  }
});

describe("old links", () => {
  test("/intake?item=n goes to /work?item=n", () => {
    expect(legacyWorkTarget("?item=7")).toBe("/work?run=7");
    expect(legacyWorkTarget("?item=7&status=open")).toBe("/work?run=7&status=open");
    expect(legacyWorkTarget("")).toBe("/work");
  });
});
