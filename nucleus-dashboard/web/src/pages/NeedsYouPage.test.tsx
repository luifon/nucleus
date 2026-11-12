// Page tests for "what needs you" (ADR-046). The dashboard has no DOM test
// environment, so the view renders to static HTML with react-dom/server for
// a fixture list, one line per source kind, and the markup is read.

import { describe, expect, test } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import { MemoryRouter } from "react-router-dom";
import type { NeedsYouKind, NeedsYouLine, NeedsYouList } from "@/lib/api";
import { NeedsYouView } from "./NeedsYouPage";

function line(kind: NeedsYouKind, number: number, route: string, source?: { label: string; text: string }): NeedsYouLine {
  return {
    kind,
    number,
    text: `${kind} #${number} · STATE-${number} → RECOMMEND-${number}`,
    state: `STATE-${number}`,
    recommendation: `RECOMMEND-${number}`,
    route,
    source_label: source?.label ?? null,
    source_text: source?.text ?? null,
    since: null,
  };
}

const FIXTURE: NeedsYouList = {
  lines: [
    line("approval_request", 30, "/approvals?request=30"),
    line("login_step", 31, "/logins?request=31"),
    line("work_item", 9, "/work?item=9"),
    line("session_question", 3, "/work?item=3"),
    line("skill_suggestion", 5, "/skills?suggestion=5", { label: "the learner's rationale", text: "<b>RATIONALE</b> [redacted]" }),
    line("knowledge_suggestion", 6, "/agents?knowledge=6"),
    line("agent_review", 7, "/agents?review=7"),
    line("failed_fire", 21, "/reminders?reminder=21"),
    line("job_application", 8, "/needs-you?application=8"),
    line("backup", 4, "/needs-you?backup=4"),
    line("work_item", 10, "https://evil.example/x"),
  ],
  unreadable: [],
};

function render(data: NeedsYouList | null, opts: { error?: string; loading?: boolean; url?: string } = {}): string {
  return renderToStaticMarkup(
    <MemoryRouter initialEntries={[opts.url ?? "/needs-you"]}>
      <NeedsYouView data={data} error={opts.error ?? null} loading={opts.loading ?? false} onRefresh={() => {}} />
    </MemoryRouter>,
  );
}

/** The href of the link around each line's number. */
function hrefs(html: string): string[] {
  return [...html.matchAll(/<a[^>]*href="([^"]*)"[^>]*>\s*<span[^>]*>#\d+/g)].map((m) => m[1].replace(/&amp;/g, "&"));
}

describe("NeedsYouView", () => {
  test("lists every fixture item, grouped by kind, each linked to its item page", () => {
    const html = render(FIXTURE);
    for (const l of FIXTURE.lines) {
      expect(html).toContain(`#${l.number}`);
      expect(html).toContain(l.state);
      expect(html).toContain(l.recommendation);
    }
    expect(hrefs(html)).toEqual([
      "/approvals?request=30",
      "/logins?request=31",
      "/work?item=9",
      "/needs-you", // an off-origin route lands on the view itself
      "/work?item=3",
      "/skills?suggestion=5",
      "/agents?knowledge=6",
      "/agents?review=7",
      "/needs-you?backup=4",
      "/reminders?reminder=21",
      "/needs-you?application=8",
    ]);
    for (const h of ["approval requests", "login steps", "work items <span class=\"opacity-70\">(2)</span>", "questions from sessions", "failed reminder fires"]) {
      expect(html).toContain(h);
    }
  });

  test("a source's own recommendation is shown labelled, as text", () => {
    const html = render(FIXTURE);
    expect(html).toContain("<summary");
    expect(html).toContain("the learner&#x27;s rationale");
    expect(html).toContain("&lt;b&gt;RATIONALE&lt;/b&gt; [redacted]");
    expect(html).not.toContain("<b>RATIONALE</b>");
    // Only the line that carries source text has a details block.
    expect(html.match(/<details/g)?.length).toBe(1);
  });

  test("an unreadable source is a warning; an empty list says nothing waits", () => {
    const html = render({ lines: [], unreadable: ["work items"] });
    expect(html).toContain("could not read work items");
    expect(html).toContain("Nothing waits on you.");
    expect(render(null, { loading: true })).toContain("loading…");
  });

  test("?application=N and ?backup=N mark their line, or say it is not in the list", () => {
    const ring = (html: string, id: string) =>
      new RegExp(`<li id="${id}" class="[^"]*ring-1 ring-\\[var\\(--color-nucleus-accent\\)\\]`).test(html);
    const app = render(FIXTURE, { url: "/needs-you?application=8" });
    expect(ring(app, "focus-job_application-8")).toBe(true);
    expect(ring(app, "focus-backup-4")).toBe(false);
    expect(app).not.toContain("is not in the list");

    const backup = render(FIXTURE, { url: "/needs-you?backup=%234" });
    expect(ring(backup, "focus-backup-4")).toBe(true);
    expect(ring(backup, "focus-job_application-8")).toBe(false);

    // Same number, other kind: the job application #4 does not exist.
    const missing = render(FIXTURE, { url: "/needs-you?application=4" });
    expect(missing).toContain("job application #4 is not in the list");
    expect(missing.match(/ring-1/g)).toBeNull();
    expect(render(FIXTURE, { url: "/needs-you?backup=99" })).toContain("off-site backup #99 is not in the list");

    // While the list loads nothing is claimed missing.
    expect(render(null, { loading: true, url: "/needs-you?application=8" })).not.toContain("is not in the list");
  });
});
