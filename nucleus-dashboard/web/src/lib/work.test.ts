import { describe, expect, test } from "vitest";
import { ApiError } from "@/lib/api/client";
import type { WorkRun } from "@/lib/api";
import { parseResponses } from "@/lib/canvas";
import { fixtureItem, fixtureMessage, fixtureReplyResult } from "./work.fixtures";
import {
  boardChoice,
  boardFor,
  boardKey,
  cancelStep,
  canvasAnswerText,
  composerHint,
  moveHighlight,
  questionStep,
  replyNotice,
  threadBlocks,
  runReplyParts,
  authorLabel,
  canApprovePlan,
  canApproveShown,
  canCancelRun,
  canCompose,
  composerPlaceholder,
  enterSends,
  itemFromSearch,
  itemHref,
  legacyRunSearch,
  nextStep,
  stageLabel,
  stageSince,
  noteParts,
  applyFilter,
  filterFromSearch,
  filterSummary,
  filterToSearch,
  sourceOptions,
  statusFilterOf,
  type ListFilter,
  planStatus,
  planVersions,
  sendReply,
  canRelease,
  canReply,
  findingKindLabel,
  findingPlace,
  holdCode,
  markRanges,
  canRetry,
  isOpenItem,
  isWorking,
  stageKind,
  surfaceLabel,
  threadOrder,
  waitingOn,
} from "./work";

const item = fixtureItem;

describe("stage labels", () => {
  test("every stage has a plain label", () => {
    const labels = ["queued", "planning", "held", "building", "testing", "reviewing", "publishing", "in_review", "merged", "not_merged", "blocked", "failed", "cancelled", "stale", "finished"].map(stageLabel);
    expect(labels).toEqual([
      "Queued", "Planning", "Held", "Building", "Testing", "Reviewing", "Publishing", "In review", "Merged", "Not merged", "Blocked", "Failed", "Cancelled", "Stale", "Finished",
    ]);
  });

  test("an in-review board without a PR URL offers only Write a message", () => {
    const b = boardFor(item({ stage: "in_review", pr_url: null }));
    expect(b.kind === "board" && b.options.map((o) => o.key)).toEqual(["write"]);
  });
});

describe("next step", () => {
  const at = Date.parse("2026-09-26T12:00:00.000Z");
  const step = (over: Partial<WorkRun>, since: string | null = null, question: { decision: "cancel" } | null = null) =>
    nextStep(item(over), { now: at, since, question });

  test("the operator's turn, highlighted", () => {
    expect(step({ plan_version: 2, plan_draft: "x" })).toEqual({ text: "Your turn: approve plan v2 or reply", tone: "mine" });
    expect(step({})).toEqual({ text: "Your turn: answer the lead's question", tone: "mine" });
    expect(step({ stage: "held" }).text).toBe("Your turn: review the hidden content, then release or cancel");
    expect(step({ stage: "in_review", pr_url: "https://example.invalid/acme/widget/pull/11" })).toEqual({ text: "Your turn: review PR #11", tone: "mine" });
    expect(step({ plan_version: 2, plan_draft: "x" }, null, { decision: "cancel" }).text).toContain("answer the question below");
  });

  test("working, with the time in the stage", () => {
    expect(step({ stage: "queued" })).toEqual({ text: "Working: preparing", tone: "working" });
    expect(step({ stage: "planning", current_task_id: "t" }).text).toContain("the lead is writing a plan");
    expect(step({ stage: "building" }, "2026-09-26T11:47:00.000Z").text).toContain("13 min");
  });

  test("blocked, failed and finished", () => {
    expect(step({ stage: "blocked", error: "the secret guard found pii-email\nmore" })).toEqual({
      text: "Blocked: the secret guard found pii-email — retry or cancel",
      tone: "down",
    });
    expect(step({ stage: "failed", failed_stage: "publishing", error: "tests failed" }).text).toBe("Failed in publishing: tests failed — retry or cancel");
    expect(step({ stage: "merged" })).toEqual({ text: "Merged", tone: "done" });
    expect(step({ stage: "not_merged" }).text).toBe("Not merged");
    expect(step({ stage: "cancelled" }).text).toBe("Cancelled");
  });

  test("the stage start is the last transition to it", () => {
    const t = [
      { to_stage: "planning", at: "a" },
      { to_stage: "building", at: "b" },
      { to_stage: "planning", at: "c" },
    ];
    expect(stageSince(t, "planning")).toBe("c");
    expect(stageSince(t, "publishing")).toBeNull();
  });
});

describe("compact thread entries", () => {
  test("a lead's reply is its whole body; the plan version comes only from the stored field", () => {
    expect(runReplyParts({ body: "Here it is.", plan_version: 2 })).toEqual({ text: "Here it is.", planVersion: 2 });
    const old = "Better.\n\n── plan v3 ──\n1. step\n── end of plan v3 ──";
    expect(runReplyParts({ body: old, plan_version: null })).toEqual({ text: old, planVersion: null });
  });

  test("a note is an icon, one line and collapsed details", () => {
    expect(noteParts({ body: "📬 Draft PR #11 opened · tests passed", details: "https://example.invalid/pull/11\n\nsummary" })).toEqual({
      kind: "pr",
      line: "Draft PR #11 opened · tests passed",
      details: "https://example.invalid/pull/11\n\nsummary",
    });
    expect(noteParts({ body: "✅ Plan v2 approved; implementation started.", details: null })).toEqual({
      kind: "approved",
      line: "Plan v2 approved; implementation started.",
      details: null,
    });
    // An old note with a long text: its first line, the rest collapsed.
    const old = noteParts({ body: `⚠️ Item #1 failed: ${"x ".repeat(120)}\nRetry from the dashboard.`, details: null });
    expect(old.kind).toBe("failed");
    expect(old.line.length).toBeLessThanOrEqual(161);
    expect(old.details).toContain("Retry from the dashboard.");
    expect(noteParts({ body: "plain note", details: null })).toEqual({ kind: "note", line: "plain note", details: null });
  });
});

describe("list filters", () => {
  const row = (id: number, stage: WorkRun["stage"], source = "github", repo = "acme/widget") => ({ ...item({ id, stage, repo }), source });
  const rows = [
    row(1, "planning"),
    row(2, "in_review"),
    row(3, "merged"),
    row(4, "not_merged"),
    row(5, "cancelled"),
    row(6, "closed"),
    row(7, "stale"),
    row(8, "held", "github", "acme/gadget"),
    row(9, "failed", "cli", "acme/widget"),
  ];
  const ids = (f: ListFilter) => applyFilter(rows, f).map((r) => r.id);

  test("each stage belongs to one status choice", () => {
    expect(rows.map((r) => statusFilterOf(r.stage))).toEqual([
      "open", "in_review", "merged", "not_merged", "cancelled", "cancelled", "stale", "open", "open",
    ]);
  });

  test("the default is Open and In review, every source", () => {
    const f = filterFromSearch(new URLSearchParams(""));
    expect(f).toEqual({ status: ["open", "in_review"], source: null });
    expect(ids(f)).toEqual([1, 2, 8, 9]);
  });

  test("status and source combine; all means no filter", () => {
    expect(ids({ status: ["merged", "not_merged"], source: null })).toEqual([3, 4]);
    expect(ids({ status: null, source: ["github:acme/gadget", "cli:acme/widget"] })).toEqual([8, 9]);
    expect(ids({ status: ["open"], source: ["github:acme/widget"] })).toEqual([1]);
    expect(ids({ status: null, source: null })).toHaveLength(rows.length);
  });

  test("the sources come from the items: one per source and repo, labelled", () => {
    expect(sourceOptions(rows)).toEqual([
      { value: "github:acme/gadget", label: "acme/gadget" },
      { value: "github:acme/widget", label: "acme/widget" },
      { value: "cli:acme/widget", label: "cli · acme/widget" },
    ]);
  });

  test("both selections live in the URL query and survive a round trip", () => {
    const base = new URLSearchParams("run=4");
    const f: ListFilter = { status: ["merged"], source: ["github:acme/widget"] };
    const p = filterToSearch(base, f);
    expect(p.get("run")).toBe("4");
    expect(p.get("status")).toBe("merged");
    expect(p.get("source")).toBe("github:acme/widget");
    expect(filterFromSearch(p)).toEqual(f);
    // The default leaves no status key; "all" is written explicitly.
    expect(filterToSearch(base, { status: ["in_review", "open"], source: null }).toString()).toBe("run=4");
    expect(filterToSearch(base, { status: null, source: null }).get("status")).toBe("all");
    expect(filterFromSearch(new URLSearchParams("status=all")).status).toBeNull();
    expect(filterFromSearch(new URLSearchParams("status=open,bogus")).status).toEqual(["open"]);
  });

  test("a run link keeps the filters, with the run first", () => {
    expect(itemHref(4)).toBe("/work?run=4");
    expect(itemHref(4, new URLSearchParams("status=merged&run=2"))).toBe("/work?run=4&status=merged");
    // An old parameter is not carried along.
    expect(itemHref(4, new URLSearchParams("item=2&status=merged"))).toBe("/work?run=4&status=merged");
  });

  test("an old run link (?item=<n>) is redirected to ?run=<n> with the rest of its query", () => {
    expect(legacyRunSearch(new URLSearchParams("item=7"))?.toString()).toBe("run=7");
    expect(legacyRunSearch(new URLSearchParams("status=merged&item=7"))?.toString()).toBe("run=7&status=merged");
    expect(legacyRunSearch(new URLSearchParams("item=7&run=9"))?.toString()).toBe("run=9");
    expect(legacyRunSearch(new URLSearchParams("run=7"))).toBeNull();
  });

  test("the summary names up to two choices", () => {
    expect(filterSummary(["Open", "In review"], 6)).toBe("Open, In review");
    expect(filterSummary([], 6)).toBe("all");
    expect(filterSummary(["A", "B", "C"], 6)).toBe("3 of 6");
  });
});

describe("plan approval", () => {
  test("needs a plan and no running turn", () => {
    expect(canApprovePlan(item())).toBe(false);
    expect(canApprovePlan(item({ plan_version: 2 }))).toBe(true);
    expect(canApprovePlan(item({ plan_version: 2, current_task_id: "abc" }))).toBe(false);
    expect(canApprovePlan(item({ plan_version: 2, stage: "building" }))).toBe(false);
  });
  test("waiting text names the plan version", () => {
    expect(waitingOn(item({ plan_version: 3 }))).toBe("plan v3 waits for approval or a reply");
    expect(waitingOn(item())).toBe("the lead asked for a reply");
    expect(waitingOn(item({ current_task_id: "t" }))).toBeNull();
  });
});

describe("actions by stage", () => {
  test("reply only in planning", () => {
    expect(canReply(item())).toBe(true);
    expect(canReply(item({ stage: "publishing" }))).toBe(false);
  });
  test("nothing waits for the operator once the pull request stage starts", () => {
    expect(waitingOn(item({ stage: "publishing", pr_url: "https://example.invalid/pull/1" }))).toBeNull();
    expect(waitingOn(item({ stage: "closed", comment_state: "posted" }))).toBeNull();
  });
  test("retry for failed items, cancel for open ones", () => {
    expect(canRetry(item({ stage: "failed" }))).toBe(true);
    expect(canRetry(item())).toBe(false);
    expect(canCancelRun(item({ stage: "failed" }))).toBe(true);
    expect(canCancelRun(item({ stage: "closed" }))).toBe(false);
    expect(canCancelRun(item({ stage: "cancelled" }))).toBe(false);
  });
});

describe("display", () => {
  test("stage colours", () => {
    expect(stageKind(item({ stage: "failed" }))).toBe("down");
    expect(stageKind(item({ stage: "closed", pr_url: "https://example.invalid/pull/1" }))).toBe("ok");
    expect(stageKind(item({ stage: "closed" }))).toBe("idle");
    expect(stageKind(item({ stage: "planning", current_task_id: "t" }))).toBe("warn");
    expect(stageKind(item({ stage: "building" }))).toBe("warn");
    expect(stageKind(item())).toBe("idle");
  });
  test("working items refresh", () => {
    expect(isWorking(item({ stage: "building" }))).toBe(true);
    expect(isWorking(item())).toBe(false);
    expect(isWorking(item({ current_task_id: "t" }))).toBe(true);
    expect(isWorking(item({ stage: "publishing" }))).toBe(true);
    expect(isWorking(item({ stage: "closed" }))).toBe(false);
  });
  test("labels", () => {
    expect(surfaceLabel(item({ surface: "dm" }))).toBe("WhatsApp DM, marked #4");
    expect(authorLabel({ author: "operator", via: "dashboard" })).toBe("you · dashboard");
    expect(authorLabel({ author: "nucleus", via: "pipeline" })).toBe("nucleus");
    const m = (id: number) => ({
      id,
      run_id: 4,
      at: "t",
      author: "agent" as const,
      via: "pipeline" as const,
      body: "b",
      pending_agent: 0,
      read_by_task: null,
      wa_state: null,
      plan_version: null,
      details: null,
    });
    expect(threadOrder([m(3), m(1), m(2)]).map((x) => x.id)).toEqual([1, 2, 3]);
  });
});

describe("held items", () => {
  test("a held item can be released or cancelled, never retried", () => {
    const h = item({ stage: "held", hold_stage: "queued" });
    expect(canRelease(h)).toBe(true);
    expect(canCancelRun(h)).toBe(true);
    expect(canRetry(h)).toBe(false);
    expect(isWorking(h)).toBe(false);
    expect(stageKind(h)).toBe("warn");
    expect(waitingOn(h)).toMatch(/release or cancel/);
    expect(canRelease(item())).toBe(false);
  });
  test("findings read as place and kind", () => {
    expect(findingPlace({ location: "comment 55", line: 3, column: 7 })).toBe("comment 55 3:7");
    expect(findingKindLabel("html_comment")).toBe("HTML comment");
    expect(findingKindLabel("something_new")).toBe("something_new");
  });
  test("the raw source is split at the finding ranges, in code points", () => {
    const text = "a\u{1F600}<!-- x -->b";
    expect(markRanges(text, [{ start: 2, end: 12 }])).toEqual([
      { text: "a\u{1F600}", flagged: false },
      { text: "<!-- x -->", flagged: true },
      { text: "b", flagged: false },
    ]);
    expect(markRanges("abc", [])).toEqual([{ text: "abc", flagged: false }]);
    expect(markRanges("abcd", [{ start: 0, end: 2 }, { start: 1, end: 3 }]).map((p) => p.flagged)).toEqual([true, false]);
    expect(holdCode("a1b2c3d4")).toBe("a1b2c3");
  });
});

describe("stale and blocked items", () => {
  test("a blocked item can be retried or cancelled", () => {
    const b = item({ stage: "blocked", error: "the secret guard found pii-email in the branch or the pull request text" });
    expect(canRetry(b)).toBe(true);
    expect(canCancelRun(b)).toBe(true);
    expect(stageKind(b)).toBe("down");
    expect(waitingOn(b)).toMatch(/secret guard/);
  });
  test("a stale item is finished and says how to start again", () => {
    const s = item({ stage: "stale", stale_reason: "the issue title or body changed after the gate was satisfied" });
    expect(canRetry(s)).toBe(false);
    expect(canCancelRun(s)).toBe(false);
    expect(stageKind(s)).toBe("down");
    expect(waitingOn(s)).toMatch(/add the label again/);
  });
});

describe("item page", () => {
  test("the deep link parameter names a positive run number", () => {
    const at = (q: string) => itemFromSearch(new URLSearchParams(q));
    expect(at("run=12")).toBe(12);
    expect(at("run= 7 ")).toBe(7);
    expect(at("")).toBeNull();
    expect(at("run=0")).toBeNull();
    expect(at("run=-3")).toBeNull();
    expect(at("run=4x")).toBeNull();
    expect(at("run=99999999999999999999")).toBeNull();
  });

  test("plan versions come from `plans`, oldest first", () => {
    const plans = [
      { version: 2, text: "two", at: "2026-09-24T11:00:00.000Z" },
      { version: 1, text: "one", at: "2026-09-24T10:00:00.000Z" },
    ];
    expect(planVersions({ plans }).map((p) => p.version)).toEqual([1, 2]);
    expect(planVersions({ plans: [] })).toEqual([]);
  });

  test("plan status and the approve button follow the version on screen", () => {
    const it = item({ plan_version: 3 });
    expect(planStatus(3, it)).toBe("proposed");
    expect(planStatus(2, it)).toBe("replaced");
    expect(planStatus(3, item({ plan_version: 3, approved_version: 3 }))).toBe("approved");
    expect(canApproveShown(it, 3)).toBe(true);
    expect(canApproveShown(it, 2)).toBe(false);
    expect(canApproveShown(it, null)).toBe(false);
    expect(canApproveShown(item({ plan_version: 3, current_task_id: "t" }), 3)).toBe(false);
  });

  test("the composer is open until the item is finished", () => {
    expect(canCompose(item())).toBe(true);
    expect(canCompose(item({ stage: "building" }))).toBe(true);
    expect(canCompose(item({ stage: "closed" }))).toBe(false);
  });

  test("Enter sends on a desktop keyboard only", () => {
    expect(enterSends({ key: "Enter", shiftKey: false }, false)).toBe(true);
    expect(enterSends({ key: "Enter", shiftKey: true }, false)).toBe(false);
    expect(enterSends({ key: "Enter", shiftKey: false, isComposing: true }, false)).toBe(false);
    expect(enterSends({ key: "Enter", shiftKey: false }, true)).toBe(false);
    expect(enterSends({ key: "a", shiftKey: false }, false)).toBe(false);
  });

  test("the keyboard hint shows only where Enter sends", () => {
    expect(composerPlaceholder(false)).toContain("Enter sends");
    expect(composerPlaceholder(true)).not.toContain("Enter");
  });

  test("a reply that reaches the agent has no note", async () => {
    const calls: [number, string][] = [];
    const ok = await sendReply(4, "looks good", async (id, text) => {
      calls.push([id, text]);
      return fixtureReplyResult();
    });
    expect(calls).toEqual([[4, "looks good"]]);
    expect(ok).toEqual({ kind: "sent", item: item(), outcome: "discussion", note: null });
  });

  test("a reply saved outside refinement carries the server's note", async () => {
    const note = "Saved. Item #4 is in implementation; the agent does not read it now.";
    const saved = await sendReply(4, "x", async () =>
      fixtureReplyResult({ run: item({ stage: "building" }), reaches_agent: false, note }),
    );
    expect(saved).toEqual({ kind: "sent", item: item({ stage: "building" }), outcome: "discussion", note });
    const noNote = await sendReply(4, "x", async () => fixtureReplyResult({ reaches_agent: false, note: null }));
    expect(noNote.kind === "sent" && noNote.note).toBe("Saved in the thread. No agent reads it now.");
  });

  test("a canvas answer is sent marked as one; typed text as text", async () => {
    const kinds: (string | undefined)[] = [];
    const post = async (_id: number, _text: string, kind?: string) => {
      kinds.push(kind);
      return fixtureReplyResult();
    };
    await sendReply(4, "<canvas-response v=\"1\" id=\"a\" type=\"decision\">{\"choice\":\"x\"}</canvas-response>", post, "canvas");
    await sendReply(4, "approve the plan", post);
    expect(kinds).toEqual(["canvas", "text"]);
  });

  test("the composer reports what Nucleus did with a message", () => {
    const r = (over: Parameters<typeof fixtureReplyResult>[0]) => replyNotice(fixtureReplyResult(over));
    expect(r({ outcome: "decision", decision: "approve_plan", reaches_agent: false })).toBe("Plan approved. Implementation starts.");
    expect(r({ outcome: "decision", decision: "cancel", reaches_agent: false })).toBe("Item cancelled.");
    expect(r({ outcome: "question", reaches_agent: false, note: "Cancel item #4? Answer yes or no." })).toMatch(/Yes or No on the board/);
    const options = "I did not understand which decision you mean.\n\nWhat each item is waiting for:";
    expect(r({ outcome: "unclear", reaches_agent: false, note: options })).toBe(options);
    expect(r({ outcome: "refused", reaches_agent: false, note: "Plan v1 is not the latest plan." })).toBe("Plan v1 is not the latest plan.");
    expect(r({ outcome: "declined", reaches_agent: false, note: null })).toBe("Nothing was done.");
  });

  test("non-2xx answers are errors", async () => {
    const empty = await sendReply(4, " ", async () => {
      throw new ApiError("/work/api/reply", 409, "The message is empty.");
    });
    expect(empty).toEqual({ kind: "error", message: "The message is empty." });
    const broken = await sendReply(4, "x", async () => {
      throw new ApiError("/work/api/reply", 500, "database locked");
    });
    expect(broken).toEqual({ kind: "error", message: "database locked" });
  });

  test("the surface is the DM or nothing yet", () => {
    expect(surfaceLabel(item({ surface: "none" }))).toBe("not on WhatsApp yet");
  });
});

describe("decision board", () => {
  const keys = (b: ReturnType<typeof boardFor>) => (b.kind === "board" ? b.options.map((o) => o.key) : b.kind);

  test("refinement with a proposed plan: approve that version, continue discussing, cancel", () => {
    const b = boardFor(item({ plan_version: 2, plan_draft: "# Plan" }));
    expect(keys(b)).toEqual(["approve", "discuss", "cancel"]);
    expect(b.kind === "board" && b.options[0].label).toBe("Approve plan v2");
    expect(b.kind === "board" && b.options[1].label).toBe("Continue discussing");
    expect(b.kind === "board" && b.options[2].label).toBe("Cancel run");
  });

  test("a run in planning (ADR-049): approve the shown version, continue discussing, cancel; merge asks once more", () => {
    const run = (over: Partial<WorkRun>) => item({ stage: "planning", plan_version: 3, plan_draft: "Result mode: branch", ...over });
    const b = boardFor(run({ plan_result_mode: "branch" }));
    expect(keys(b)).toEqual(["approve", "discuss", "cancel"]);
    expect(b.kind === "board" && b.options[0].label).toBe("Approve plan v3 (branch)");
    expect(b.kind === "board" && b.title).toBe("Plan v3 waits for your decision (result mode branch).");
    const m = boardFor(run({ plan_result_mode: "merge" }));
    expect(keys(m)).toEqual(["approve_merge", "discuss", "cancel"]);
    expect(m.kind === "board" && m.options[0].label).toBe("Approve plan v3 (merge)");
    expect(boardFor(run({ current_task_id: "t" }))).toMatchObject({ kind: "board" });
    expect(keys(boardFor(run({ current_task_id: "t" })))).toEqual(["write"]);
    expect(boardFor(run({ plan_version: 0, plan_draft: null }))).toEqual({ kind: "composer" });
  });

  test("a run in building: request a change, cancel; finished is closed", () => {
    const b = boardFor(item({ stage: "building", plan_version: 3, approved_version: 3 }));
    expect(keys(b)).toEqual(["write", "cancel"]);
    expect(b.kind === "board" && b.options[0].label).toBe("Request a change");
    expect(b.kind === "board" && b.title).toBe("Plan v3 is approved; its items wait for the build step.");
    expect(boardFor(item({ stage: "finished" }))).toEqual({ kind: "closed" });
    expect(stageLabel("planning")).toBe("Planning");
    expect(stageLabel("building")).toBe("Building");
  });

  test("refinement with no plan while the agent waits: the composer, no board", () => {
    expect(boardFor(item())).toEqual({ kind: "composer" });
  });

  test("held: release bound to the hold, continue discussing, cancel", () => {
    const b = boardFor(item({ stage: "held", hold_hash: "a1b2c3d4e5f6" }));
    expect(keys(b)).toEqual(["release", "discuss", "cancel"]);
    expect(b.kind === "board" && b.options[0].label).toBe("Release (hold a1b2c3)");
  });

  test("failed or blocked: retry, cancel", () => {
    for (const stage of ["failed", "blocked"] as const) {
      const b = boardFor(item({ stage, failed_stage: "publishing" }));
      expect(keys(b)).toEqual(["retry", "cancel"]);
      expect(b.kind === "board" && b.title).toContain("in publishing");
    }
  });

  test("while an agent works: the status line and Write a message", () => {
    const cases: [Partial<WorkRun>, string][] = [
      [{ stage: "planning", current_task_id: "t", plan_version: 2, plan_draft: "x" }, "writing a reply (plan v2"],
      [{ stage: "testing" }, "runs the tests"],
      [{ stage: "reviewing" }, "reviewer"],
      [{ stage: "publishing" }, "publishes the result"],
      [{ stage: "queued" }, "preparing"],
    ];
    for (const [over, status] of cases) {
      const b = boardFor(item(over));
      expect(keys(b)).toEqual(["write"]);
      expect(b.kind === "board" && b.title).toContain(status);
    }
  });

  test("finished items show neither the board nor the composer", () => {
    for (const stage of ["closed", "cancelled", "stale", "merged", "not_merged"] as const) {
      expect(boardFor(item({ stage }))).toEqual({ kind: "closed" });
      expect(isOpenItem(stage)).toBe(false);
    }
  });

  test("an item in review waits for the PR review and stays open", () => {
    const b = boardFor(item({ stage: "in_review", pr_url: "https://example.invalid/acme/widget/pull/11" }));
    expect(b.kind === "board" && b.title).toContain("waits for your review");
    expect(isOpenItem("in_review")).toBe(true);
    expect(stageKind(item({ stage: "merged" }))).toBe("ok");
    expect(stageKind(item({ stage: "not_merged" }))).toBe("idle");
  });

  test("the board comes back when what it offers changes", () => {
    const a = boardKey(item({ plan_version: 1 }));
    expect(boardKey(item({ plan_version: 1 }))).toBe(a);
    expect(boardKey(item({ plan_version: 2 }))).not.toBe(a);
    expect(boardKey(item({ plan_version: 1, current_task_id: "t" }))).not.toBe(a);
    expect(boardKey(item({ stage: "building", plan_version: 1 }))).not.toBe(a);
  });

  test("steps: cancel asks once more; a server question binds what it names", () => {
    expect(cancelStep(4).title).toMatch(/^Cancel run #4\?/);
    expect(cancelStep(4).options.map((o) => o.key)).toEqual(["yes", "no"]);
    expect(questionStep(4, { decision: "approve_plan", plan_version: 3, hold_hash: null }).title).toMatch(/^Approve plan v3 of run #4\?/);
    expect(questionStep(4, { decision: "release", plan_version: null, hold_hash: "ffeedd001122" }).title).toContain("hold ffeedd");
    expect(questionStep(4, { decision: "cancel", plan_version: null, hold_hash: null }).options.map((o) => o.label)).toEqual(["Yes", "No"]);
  });

  test("arrow keys move the highlight and wrap; Home and End jump; other keys do nothing", () => {
    expect(moveHighlight(0, "ArrowDown", 3)).toBe(1);
    expect(moveHighlight(2, "ArrowDown", 3)).toBe(0);
    expect(moveHighlight(0, "ArrowUp", 3)).toBe(2);
    expect(moveHighlight(1, "ArrowLeft", 3)).toBe(0);
    expect(moveHighlight(1, "ArrowRight", 3)).toBe(2);
    expect(moveHighlight(1, "Home", 3)).toBe(0);
    expect(moveHighlight(0, "End", 3)).toBe(2);
    expect(moveHighlight(0, "Enter", 3)).toBeNull();
    expect(moveHighlight(0, "a", 3)).toBeNull();
    expect(moveHighlight(0, "ArrowDown", 0)).toBeNull();
  });

  test("the composer hint says what happens to a message in each stage", () => {
    expect(composerHint("planning")).toBeNull();
    expect(composerHint("held")).toMatch(/decision in your own words/);
    expect(composerHint("building")).toContain("the lead reads replies only in planning");
  });
});

describe("older canvas answers in the thread", () => {
  const block = `<canvas v="1" type="decision" id="fmt" title="Output format">{"options":[{"key":"j","label":"JSON"},{"key":"y","label":"YAML"}]}</canvas>`;
  const agent = fixtureMessage(1, { author: "agent", body: `Which format?\n${block}` });
  const answer = fixtureMessage(2, { author: "operator", via: "dashboard", body: `<canvas-response v="1" id="fmt" type="decision">\n{"choice":"y"}\n</canvas-response>` });

  test("the operator's answer names the option label", () => {
    const blocks = threadBlocks([agent, answer]);
    expect([...blocks.keys()]).toEqual(["fmt"]);
    const [r] = parseResponses(answer.body);
    expect(canvasAnswerText(r, blocks.get("fmt"))).toBe("Output format: YAML");
    expect(canvasAnswerText(r, undefined)).toBe("fmt: y");
  });
});

describe("runs on the run states: next step and board choices (ADR-049 P3 review)", () => {
  test("P3-04: every run state has a next step", () => {
    const at = { now: Date.parse("2026-11-18T10:00:00Z"), since: null, question: null };
    const base = item({});
    expect(nextStep({ ...base, stage: "planning", plan_version: 2, plan_draft: "x", current_task_id: null }, at).text).toBe("Your turn: approve plan v2 or reply");
    expect(nextStep({ ...base, stage: "planning", plan_version: 0, plan_draft: null, current_task_id: null }, at).text).toBe("Your turn: answer the lead's question");
    for (const stage of ["building", "testing", "reviewing", "publishing", "finished"] as const) {
      expect(nextStep({ ...base, stage }, at)?.text, stage).toBeTruthy();
    }
  });

  test("P3-10: approve (merge) asks once more and the yes submits the version the board showed", () => {
    const it = { plan_version: 3, hold_hash: null };
    expect(boardChoice({ key: "approve_merge" }, "options", false, it)).toEqual({ do: "step", step: "merge" });
    expect(boardChoice({ key: "yes" }, "merge", false, it)).toEqual({ do: "approve", version: 3 });
    expect(boardChoice({ key: "no" }, "merge", false, it)).toEqual({ do: "step", step: "options" });
    expect(boardChoice({ key: "approve" }, "options", false, it)).toEqual({ do: "approve", version: 3 });
    expect(boardChoice({ key: "yes" }, "cancel", false, it)).toEqual({ do: "cancel" });
    expect(boardChoice({ key: "yes" }, "merge", true, it)).toEqual({ do: "answer", yes: true });
  });
});

describe("the new-work field's errors (review C12-02)", () => {
  test("a locked operator gate asks for the unlock; other errors show their message", async () => {
    const { ApiError } = await import("./api/client");
    const { startErrorText, START_NEEDS_UNLOCK } = await import("./work");
    expect(startErrorText(new ApiError("/work/api/start", 401, "locked"))).toBe(START_NEEDS_UNLOCK);
    expect(startErrorText(new ApiError("/work/api/start", 409, "intake is busy; try again"))).toBe("intake is busy; try again");
    expect(startErrorText("x")).toBe("x");
  });
});
