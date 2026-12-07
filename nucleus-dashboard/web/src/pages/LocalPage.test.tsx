// Local pages (ADR-053): the frame and the empty states. The dashboard has
// no DOM test environment, so the view renders to static HTML.

import { describe, expect, test } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import type { LocalPageView } from "@/lib/api";
import { LocalPageBody } from "./LocalPage";

const PAGES: LocalPageView[] = [
  { slug: "example", title: "Example", available: true, reason: null, frame_url: "/local-pages/example/1-ab/index.html" },
  { slug: "broken", title: "Broken", available: false, reason: "dir \"x\" must be an absolute path", frame_url: null },
];

const render = (slug: string, pages: LocalPageView[] | null, error: string | null = null) =>
  renderToStaticMarkup(<LocalPageBody slug={slug} pages={pages} error={error} loading={false} />);

describe("local page", () => {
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
});
