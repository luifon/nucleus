// Local pages (ADR-053): the frame and the empty states. The dashboard has
// no DOM test environment, so the view renders to static HTML.

import { describe, expect, test } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import type { LocalPageView } from "@/lib/api";
import { LocalPageBody } from "./LocalPage";

const PAGES: LocalPageView[] = [
  { slug: "example", title: "Example", kind: "static", available: true, reason: null, frame_url: "/local-pages/example/1-ab/index.html", sandbox: "allow-scripts" },
  {
    slug: "tabs",
    title: "Tabs",
    kind: "static",
    available: true,
    reason: null,
    frame_url: "/local-pages/tabs/1-ab/index.html",
    sandbox: "allow-scripts allow-popups allow-popups-to-escape-sandbox",
  },
  { slug: "broken", title: "Broken", kind: "static", available: false, reason: "dir \"x\" must be an absolute path", frame_url: null, sandbox: null },
  { slug: "app", title: "Example app", kind: "live", available: true, reason: null, frame_url: "https://app.example.test:8443/start?x=1", sandbox: null },
  {
    slug: "same",
    title: "Same",
    kind: "live",
    available: false,
    reason: "url \"https://dash.example.test/\" is on the dashboard's own origin https://dash.example.test",
    frame_url: null,
    sandbox: null,
  },
];

const render = (slug: string, pages: LocalPageView[] | null, error: string | null = null) =>
  renderToStaticMarkup(<LocalPageBody slug={slug} pages={pages} error={error} loading={false} />);

/** The whole value of the frame's `sandbox` attribute. */
const sandboxOf = (html: string) => html.match(/<iframe[^>]*\ssandbox="([^"]*)"/)?.[1];

describe("local page", () => {
  test("the frame's sandbox is the list's value for a static page and fixed for a live page", () => {
    expect(sandboxOf(render("tabs", PAGES))).toBe("allow-scripts allow-popups allow-popups-to-escape-sandbox");
    expect(sandboxOf(render("example", PAGES))).toBe("allow-scripts");
    expect(sandboxOf(render("app", PAGES))).toBe("allow-scripts allow-same-origin allow-forms allow-downloads");
  });

  test("a live page's frame does not take a sandbox from the list", () => {
    const page = { ...PAGES.find((p) => p.slug === "app")!, sandbox: "allow-scripts allow-popups" };
    expect(sandboxOf(render("app", [page]))).toBe("allow-scripts allow-same-origin allow-forms allow-downloads");
  });

  test("a static page for which the list has no sandbox gets no frame", () => {
    const { sandbox: _, ...older } = PAGES[0];
    for (const page of [{ ...older, sandbox: null }, older as LocalPageView]) {
      const html = render("example", [page]);
      expect(html).not.toContain("<iframe");
      expect(html).toContain("not available: the dashboard gave no sandbox for this page");
    }
  });

  test("an available page is a frame with scripts and an opaque origin", () => {
    const html = render("example", PAGES);
    const frame = html.match(/<iframe[^>]*>/)?.[0] ?? "";
    expect(frame).toContain('sandbox="allow-scripts"');
    expect(frame).not.toContain("allow-same-origin");
    expect(frame).not.toMatch(/allow-(top-navigation|popups|forms|modals)/);
    expect(frame).toContain('src="/local-pages/example/1-ab/index.html"');
    expect(frame).toContain('title="Example"');
    expect(frame).toContain('referrerPolicy="no-referrer"');
    expect(frame).toContain("h-full w-full");
  });

  test("an unavailable page shows its reason in the empty state, with no frame", () => {
    const html = render("broken", PAGES);
    expect(html).not.toContain("<iframe");
    expect(html).toContain("not available: dir &quot;x&quot; must be an absolute path");
    expect(html).toContain(">Broken</h1>");
  });

  test("an unknown slug and a failed list are explained, with no frame", () => {
    expect(render("nope", PAGES)).toContain("no local page has the slug &quot;nope&quot;");
    const failed = render("example", null, "ApiError: 401");
    expect(failed).toContain("could not be read: ApiError: 401");
    expect(failed).not.toContain("<iframe");
  });

  test("a live page is a frame of its address with its own origin and no features", () => {
    const html = render("app", PAGES);
    const frame = html.match(/<iframe[^>]*>/)?.[0] ?? "";
    expect(frame).toContain('src="https://app.example.test:8443/start?x=1"');
    expect(frame).toContain('sandbox="allow-scripts allow-same-origin allow-forms allow-downloads"');
    expect(frame).not.toMatch(/allow-(top-navigation|popups|modals|storage-access|presentation|pointer-lock)/);
    expect(frame).not.toMatch(/\sallow=/);
    expect(frame).toContain('referrerPolicy="no-referrer"');
    expect(frame).toContain('title="Example app"');
  });

  test("a live page has the line with its title, its host and a new-tab link", () => {
    const html = render("app", PAGES);
    const line = html.slice(0, html.indexOf("<iframe"));
    expect(line).toContain(">Example app</span>");
    expect(line).toContain("outside address: app.example.test:8443");
    const link = line.match(/<a [^>]*>/)?.[0] ?? "";
    expect(link).toContain('href="https://app.example.test:8443/start?x=1"');
    expect(link).toContain('target="_blank"');
    expect(link).toContain('rel="noopener noreferrer"');
    expect(line).toContain("open in a new tab");
  });

  test("a live page that refuses to be framed: the hint and the link are always shown", () => {
    // The browser does not tell the dashboard when the other app refuses
    // the frame, so the hint is part of every live page's line.
    const line = render("app", PAGES).split("<iframe")[0];
    expect(line).toContain("If the frame stays empty or shows an error, that app does not allow this dashboard to frame it");
    expect(line).toContain("X-Frame-Options or frame-ancestors, set on that app");
    expect(line).toContain("open in a new tab");
  });

  test("a live page that is not available shows its reason, with no frame and no link", () => {
    const html = render("same", PAGES);
    expect(html).not.toContain("<iframe");
    expect(html).not.toContain("open in a new tab");
    expect(html).toContain("not available: url &quot;https://dash.example.test/&quot; is on the dashboard&#x27;s own origin");
  });
});
