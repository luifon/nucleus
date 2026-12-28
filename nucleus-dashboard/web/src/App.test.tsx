// The dashboard sidebar and its routes.

import { readFileSync } from "node:fs";
import { renderToStaticMarkup } from "react-dom/server";
import { MemoryRouter } from "react-router-dom";
import { describe, expect, test } from "vitest";
import App, { LocalPagesNav, ROUTES, SIDEBAR_GROUPS } from "./App";
import type { LocalPageView } from "./lib/api";

describe("sidebar", () => {
  // ADR-052 fourteenth round, second part: the "observability" group went
  // with the status and usage pages.
  test("one group: daily", () => {
    expect(SIDEBAR_GROUPS).toEqual(["daily"]);
    const labels = (g: string) => ROUTES.filter((r) => r.group === g).map((r) => r.label);
    expect(labels("daily")).toEqual(["home", "documents"]);
    expect(ROUTES.map((r) => r.label)).toEqual(["home", "documents"]);
  });

  test("home is the root route; the status and usage pages are gone", () => {
    expect(ROUTES.find((route) => route.label === "home")?.path).toBe("/");
    expect(ROUTES.find((route) => route.label === "status")).toBeUndefined();
    expect(ROUTES.find((route) => route.label === "usage")).toBeUndefined();
  });
});

describe("local pages (ADR-053)", () => {
  const page = (slug: string, title: string): LocalPageView => ({
    slug,
    title,
    kind: "static",
    available: true,
    reason: null,
    frame_url: `/local-pages/${slug}/1-ab/index.html`,
    sandbox: "allow-scripts",
  });
  const livePage = (slug: string, title: string): LocalPageView => ({
    slug,
    title,
    kind: "live",
    available: true,
    reason: null,
    frame_url: "https://app.example.test/",
    sandbox: null,
  });

  test("the navigation lists each local page after the built-in groups", () => {
    const html = renderToStaticMarkup(
      <MemoryRouter initialEntries={["/pages/beta"]}>
        <LocalPagesNav pages={[page("alpha", "Alpha"), page("beta", "Beta"), livePage("gamma", "Gamma")]} onNavigate={() => {}} />
      </MemoryRouter>,
    );
    expect(html).toContain(">local</div>");
    expect(html).toContain('href="/pages/alpha"');
    expect(html).toContain('href="/pages/beta"');
    // A live page is listed in the same section, by its dashboard path.
    expect(html).toContain('href="/pages/gamma"');
    expect(html.match(/>local<\/div>/g)).toHaveLength(1);
    expect(html).not.toContain("app.example.test");
    expect(html.indexOf("Alpha")).toBeLessThan(html.indexOf("Beta"));
    // The open page is marked active with the accent colour.
    expect(html).toMatch(/href="\/pages\/beta"[^>]*aria-current="page"|aria-current="page"[^>]*href="\/pages\/beta"/);
    expect(html).not.toContain("<iframe");
  });

  test("no local pages, no section", () => {
    const html = renderToStaticMarkup(
      <MemoryRouter>
        <LocalPagesNav pages={[]} onNavigate={() => {}} />
      </MemoryRouter>,
    );
    expect(html).toBe("");
  });

  test("every page of the web app is a slug the server refuses", () => {
    const rust = readFileSync(new URL("../../api/src/handlers/local_pages.rs", import.meta.url), "utf8");
    const reserved = rust.match(/RESERVED_SLUGS: &\[&str\] = &\[([^\]]*)\]/)?.[1] ?? "";
    for (const r of ROUTES) {
      const first = r.path.split("/")[1];
      if (first) expect(reserved, r.path).toContain(`"${first}"`);
    }
    expect(reserved).toContain('"pages"');
  });
});

describe("registered screens", () => {
  test.each([["/", "Loading home"]])("%s renders its own surface", (path, marker) => {
    const rendered = renderToStaticMarkup(<MemoryRouter initialEntries={[path]}><App /></MemoryRouter>);
    expect(rendered).toContain(marker);
  });

  // ADR-052 fourteenth round, second part: the status and usage pages are
  // gone; each path is an unknown page like any other, and no link names it.
  test.each(["/status", "/usage"])("%s renders as any other unknown page", (path) => {
    const render = (p: string) => renderToStaticMarkup(<MemoryRouter initialEntries={[p]}><App /></MemoryRouter>);
    expect(render(path)).toBe(render("/no-such-page"));
    expect(render(path)).not.toContain(`href="${path}"`);
    expect(render(path)).not.toContain(">observability</div>");
  });

  // ADR-052 ninth round: the operator access page is gone; its path is an
  // unknown page like any other.
  test("/operator renders as any other unknown page", () => {
    const render = (path: string) => renderToStaticMarkup(<MemoryRouter initialEntries={[path]}><App /></MemoryRouter>);
    expect(render("/operator")).toBe(render("/no-such-page"));
    expect(render("/operator")).not.toContain("operator access");
  });

  // ADR-052 ninth round: the diary page is gone too.
  test("/diary renders as any other unknown page", () => {
    const render = (path: string) => renderToStaticMarkup(<MemoryRouter initialEntries={[path]}><App /></MemoryRouter>);
    expect(render("/diary")).toBe(render("/no-such-page"));
    expect(render("/diary")).not.toContain('href="/diary"');
  });
});
