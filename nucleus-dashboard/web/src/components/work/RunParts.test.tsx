// The run page's parts (ADR-049 P12): what the page shows of a run's items,
// join, gates, result and merge blockers, the decision board for every run
// state, and the literal rendering of every text a lead, a builder or a
// reviewer produced. Static markup, as in ItemPage.test.tsx.

import { describe, expect, test } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import type { ReactElement } from "react";
import { MemoryRouter } from "react-router-dom";
import type { WorkRun, WorkStage } from "@/lib/api";
import { fixtureDetail, fixtureItem, fixtureMessage, fixturePlans, fixtureRunItem, fixtureRunView } from "@/lib/work.fixtures";
import { boardFor } from "@/lib/work";
import ItemDetails from "./ItemDetails";
import ItemThread from "./ItemThread";
import PlanPanel from "./PlanPanel";
import RunParts from "./RunParts";

const noop = () => {};
const noAct = async () => true;

function render(el: ReactElement): string {
  return renderToStaticMarkup(<MemoryRouter initialEntries={["/work?run=4"]}>{el}</MemoryRouter>);
}

/** A three-item run: two plan items built on a node and the control plane,
 *  a conflict on the second, and its resolve item building. */
function threeItemRun() {
  return fixtureRunView({
    items: [
      fixtureRunItem({ seq: 1, key: "parser", title: "Add the parser", level: "hard", state: "joined", node: "node-a", runner: "claude", attempts: 1, build_status: "passed", head_sha: "a".repeat(40), join_sha: "b".repeat(40) }),
      fixtureRunItem({
        seq: 2,
        key: "cli",
        title: "Wire the CLI",
        level: "simple",
        state: "conflict",
        depends_on: [1],
        attempts: 2,
        build_status: "passed",
        conflict_files: ["src/cli.rs", "src/main.rs"],
        conflict_sha: "c".repeat(40),
      }),
      fixtureRunItem({ seq: 3, key: "resolve-cli", kind: "resolve", title: "Resolve the conflict of cli", level: "hard", state: "building", node: "node-b", depends_on: [2] }),
    ],
    integration: {
      result_mode: "branch",
      result_applied: "branch",
      forced_reason: null,
      integration_sha: "d".repeat(40),
      tested_sha: "d".repeat(40),
      fix_rounds: 0,
      merged_sha: null,
      merged_at: null,
      pushed_sha: "d".repeat(40),
      branch: "nucleus/run-4",
      pr_url: null,
    },
    gates: [
      { name: "tests", state: "passed", sha: "d".repeat(40) },
      { name: "review", state: "pending", sha: "e".repeat(40) },
      { name: "secrets", state: "passed", sha: "d".repeat(40) },
    ],
  });
}

describe("the run's parts", () => {
  test("each item's node, runner, model and state; the conflict and its resolve item; the gates with their commits; the result", () => {
    const html = render(<RunParts run={fixtureItem({ plan_version: 2, approved_version: 2, plan_result_mode: "branch" })} view={threeItemRun()} />);
    expect(html).toContain("plan v2 · 3 items · result mode branch");
    // Items: node (or the control plane), runner, model not recorded, state.
    expect(html).toContain("node node-a");
    expect(html).toContain("node control plane");
    expect(html).toContain("node node-b");
    expect(html).toContain("runner claude");
    expect(html).toContain("runner not recorded");
    expect(html).toContain("model not recorded");
    expect(html).toContain("lead: runner not recorded · model not recorded");
    expect([...html.matchAll(/data-item-state[^>]*>([a-z]+)</g)].map((m) => m[1])).toEqual(["joined", "conflict", "building"]);
    expect(html).toContain("after #1");
    expect(html).toContain("2 attempts");
    // The join: the integration commit, the conflict and the resolve item.
    expect(html).toContain("integration commit <code");
    expect(html).toContain("dddddddddd");
    expect(html).toContain("item #2 conflicted with cccccccccc in 2 files");
    expect(html).toContain("src/cli.rs");
    expect(html).toContain("resolve item #3");
    // The three gates with the commit each is about.
    expect([...html.matchAll(/data-gate="([a-z]+)"/g)].map((m) => m[1])).toEqual(["tests", "review", "secrets"]);
    expect(html).toContain("no result for this commit");
    expect(html).toContain("eeeeeeeeee");
    // The result.
    expect(html).toContain("published as branch");
    expect(html).toContain("nucleus/run-4");
  });

  test("a pull request result is a link; a merged run shows its merge commit", () => {
    const v = threeItemRun();
    v.integration = { ...v.integration!, result_applied: "draft_pr", pr_url: "https://github.com/acme/widget/pull/12", merged_sha: null };
    const html = render(<RunParts run={fixtureItem()} view={v} />);
    expect(html).toContain("published as draft PR");
    expect(html).toContain('href="https://github.com/acme/widget/pull/12"');
    v.integration = { ...v.integration!, result_applied: "merge", merged_sha: "f".repeat(40) };
    expect(render(<RunParts run={fixtureItem()} view={v} />)).toContain("merged <code>ffffffffff</code>");
  });

  test("the reasons a run is not merged by code are listed as the server stored them", () => {
    const v = fixtureRunView({
      merge_blockers: [
        "published as branch: the tests did not run",
        "on macOS the command sandbox does not count for a merge (launchd could not be shown closed)",
        "another repository allows unsandboxed commands",
      ],
    });
    const html = render(<RunParts run={fixtureItem({ plan_result_mode: "merge" })} view={v} />);
    expect(html).toContain("not merged by code");
    expect([...html.matchAll(/<li class="break-words">([^<]*)<\/li>/g)].map((m) => m[1])).toEqual(v.merge_blockers);
    expect(render(<RunParts run={fixtureItem()} view={fixtureRunView()} />)).not.toContain("not merged by code");
  });
});

describe("the decision board for every run state", () => {
  const keys = (stage: WorkStage, over: Partial<WorkRun> = {}) => {
    const b = boardFor(fixtureItem({ stage, ...over }));
    return b.kind === "board" ? b.options.map((o) => o.key) : b.kind;
  };

  test("each state offers exactly its code-built options", () => {
    const plan = { plan_version: 3, plan_draft: "x" };
    const expected: Record<WorkStage, ReturnType<typeof keys>> = {
      queued: ["write"],
      planning: ["approve", "discuss", "cancel"],
      building: ["write", "cancel"],
      testing: ["write"],
      reviewing: ["write"],
      publishing: ["write"],
      held: ["release", "discuss", "cancel"],
      failed: ["retry", "cancel"],
      blocked: ["retry", "cancel"],
      in_review: ["open_pr", "write"],
      finished: "closed",
      merged: "closed",
      not_merged: "closed",
      closed: "closed",
      cancelled: "closed",
      stale: "closed",
    };
    for (const [stage, want] of Object.entries(expected) as [WorkStage, ReturnType<typeof keys>][]) {
      expect([stage, keys(stage, { ...plan, plan_result_mode: "branch", pr_url: "https://github.com/acme/widget/pull/3" })]).toEqual([stage, want]);
    }
    // Planning: merge asks once more; the lead still writing: no approval;
    // no plan yet: the composer.
    expect(keys("planning", { ...plan, plan_result_mode: "merge" })).toEqual(["approve_merge", "discuss", "cancel"]);
    expect(keys("planning", { ...plan, current_task_id: "t" })).toEqual(["write"]);
    expect(keys("planning", { plan_version: 0, plan_draft: null })).toBe("composer");
    // In review without a PR link: no link option.
    expect(keys("in_review", { pr_url: null })).toEqual(["write"]);
  });

  test("every approval names the plan version shown and its result mode", () => {
    for (const [mode, label] of [
      ["branch", "Approve plan v5 (branch)"],
      ["draft_pr", "Approve plan v5 (draft PR)"],
      ["merge", "Approve plan v5 (merge)"],
    ] as const) {
      const b = boardFor(fixtureItem({ stage: "planning", plan_version: 5, plan_draft: "x", plan_result_mode: mode }));
      expect(b.kind === "board" && b.options[0].label).toBe(label);
    }
  });
});

describe("agent-produced text is rendered literally", () => {
  // Markdown, HTML, a link and a canvas block: none may become markup, a
  // link or an option.
  const evil = '**bold** <b>tag</b> <a href="https://evil.example.com">x</a> [link](https://evil.example.com) <canvas v="1" type="decision" id="q" title="T">{"options":[{"key":"a","label":"Approve"}]}</canvas>';

  const noMarkup = (html: string) => {
    expect(html).not.toContain("<strong");
    expect(html).not.toContain("<b>");
    expect(html).not.toContain('href="https://evil.example.com"');
    expect(html).not.toContain("<canvas");
    expect(html).not.toContain("data-canvas");
    expect(html).toContain("&lt;b&gt;tag&lt;/b&gt;");
    expect(html).toContain("**bold**");
  };

  test("item titles, conflicted paths, item errors and review findings", () => {
    const v = fixtureRunView({
      items: [fixtureRunItem({ title: evil, error: evil, conflict_files: [evil], conflict_sha: "c".repeat(40), state: "conflict" })],
      integration: {
        result_mode: "branch",
        result_applied: null,
        forced_reason: null,
        integration_sha: "d".repeat(40),
        tested_sha: null,
        fix_rounds: 0,
        merged_sha: null,
        merged_at: null,
        pushed_sha: null,
        branch: null,
        pr_url: null,
      },
      reviews: [{ sha: "d".repeat(40), runner: "codex", task_id: "t1", high: 1, findings: [{ severity: "high", file: evil, line: 3, summary: evil }], created_at: "2026-11-19T10:00:00Z" }],
    });
    const html = render(<RunParts run={fixtureItem()} view={v} />);
    noMarkup(html);
    expect(html.split("&lt;b&gt;tag&lt;/b&gt;").length - 1).toBe(5);
    expect(html).not.toContain("<button");
  });

  test("the lead's replies in the thread", () => {
    const html = render(<ItemThread item={fixtureItem({ stage: "testing" })} messages={[fixtureMessage(1, { author: "agent", body: evil })]} visible onSent={noop} />);
    noMarkup(html);
    expect(html).toContain("data-literal");
  });

  test("the plan text", () => {
    const html = render(<PlanPanel item={fixtureItem({ stage: "planning", plan_version: 1, plan_draft: evil })} versions={fixturePlans(evil)} busy={false} act={noAct} />);
    noMarkup(html);
  });

  test("the builder summary, the test output and the run's details", () => {
    const detail = fixtureDetail(fixtureItem({ stage: "testing", impl_summary: evil, tests_status: "failed", tests_output: evil }), {
      run_view: fixtureRunView({ items: [fixtureRunItem({ title: evil })] }),
    });
    const html = render(<ItemDetails detail={detail} now={Date.parse("2026-11-19T10:00:00Z")} busy={false} act={async () => true} />);
    noMarkup(html);
    expect(html.split("&lt;b&gt;tag&lt;/b&gt;").length - 1).toBe(3);
  });
});

describe("runner and model (ADR-049 C2)", () => {
  test("each item's and the lead's runner and model are plain text", () => {
    const v = fixtureRunView({
      items: [fixtureRunItem({ runner: "claude-code", model: "m-<b>hard</b>" })],
      lead_runner: "claude-code",
      lead_model: "default",
    });
    const html = render(<RunParts run={fixtureItem()} view={v} />);
    expect(html).toContain("lead: runner claude-code · model default");
    expect(html).toContain("runner claude-code");
    expect(html).toContain("model m-&lt;b&gt;hard&lt;/b&gt;");
    expect(html).not.toContain("<b>hard");
  });
});

describe("the usage guard's wait (ADR-049 C5)", () => {
  test("a waiting run shows the code-owned reason as plain text; a run that does not wait shows none", () => {
    const waiting = fixtureRunView({ usage_wait: "waiting for usage: 80% used, 64% allowed now (reading 5 min old)", usage_wait_since: "2026-11-19T10:00:00Z" });
    const html = render(<RunParts run={fixtureItem()} view={waiting} />);
    expect(html).toContain("data-usage-wait");
    expect(html).toContain("waiting for usage: 80% used, 64% allowed now (reading 5 min old)");
    expect(html).toContain("since 2026-11-19T10:00:00Z");
    expect(render(<RunParts run={fixtureItem()} view={fixtureRunView()} />)).not.toContain("data-usage-wait");
  });
});

describe("conflicted paths are bounded (review P12-03)", () => {
  test("the page lists the paths it got and counts the rest", () => {
    const v = {
      ...threeItemRun(),
      items: [fixtureRunItem({ state: "conflict", conflict_files: ["a.rs", "b.rs"], conflict_more: 7, conflict_sha: "c".repeat(40) })],
    };
    const html = render(<RunParts run={fixtureItem()} view={v} />);
    expect(html).toContain("in 9 files");
    expect(html).toContain("and 7 more");
  });
});
