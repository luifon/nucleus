// ADR-049 package "runner": the runner interface, the start-screen table,
// the USER rule, and the byte-identical start of a live session.

import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  RUNNERS,
  accountName,
  addDirsWithPrivateSkills,
  buildClaudeArgs,
  ensureTmuxAccountEnv,
  envPrefix,
  launchEnv,
  launchEnvWith,
  missingAccountVars,
  missingInTmuxListing,
  newWindowArgs,
  sessionConfigEnv,
  waitForTuiReady,
  waitOutAutoModeNotice,
  type SpawnOptions,
} from "./claude_session.js";
import { sandboxSettings } from "./sandbox.js";
import { sessionAllowedTools, sessionDenyRules, sessionTestRoot } from "./instance.js";
import {
  StartError,
  autoModeNoticePossible,
  classifyScreen,
  failingScreen,
  firstLines,
} from "./start_screens.js";

const here = path.dirname(fileURLToPath(import.meta.url));
const FIXTURES = path.resolve(here, "../../../core/testdata/start_screens.json");

function tmuxRun(args: string[], env?: NodeJS.ProcessEnv): Promise<{ code: number; stdout: string; stderr: string }> {
  return new Promise((resolve, reject) => {
    const child = spawn("tmux", args, { stdio: ["ignore", "pipe", "pipe"], env: env ?? process.env });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (b) => (stdout += b.toString()));
    child.stderr.on("data", (b) => (stderr += b.toString()));
    child.on("error", reject);
    child.on("close", (code) => resolve({ code: code ?? -1, stdout, stderr }));
  });
}

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

function tmp(prefix: string): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix));
}

// ── start screens ────────────────────────────────────────────────────────

test("runner: every shared fixture screen is classified as recorded", () => {
  const fixtures = JSON.parse(fs.readFileSync(FIXTURES, "utf8")) as { name: string; screen: string; expect: string | null }[];
  assert.ok(fixtures.length >= 9);
  for (const f of fixtures) {
    assert.equal(classifyScreen(f.screen)?.id ?? null, f.expect, f.name);
  }
});

test("runner: failing screens are named errors with code-owned text; quoted history is not a screen", () => {
  const e = failingScreen("❯ \n  Not logged in · Please run /login\n⏵⏵ auto mode on");
  assert.ok(e instanceof StartError);
  assert.equal(e.reason, "not-logged-in");
  assert.match(e.message, /^The session did not start \(not-logged-in\): Claude Code says it is not logged in/);
  assert.equal(failingScreen("Select login method:\n ❯ 1. Claude account with subscription")?.reason, "login-picker");
  assert.equal(failingScreen(" Adding a new directory:\n ❯ 1. Yes, add it")?.reason, "added-folder-confirmation");
  assert.equal(failingScreen('● The pane said "Not logged in · Please run /login".\n❯ \n⏵⏵ auto mode on'), null);
  assert.equal(failingScreen("Do you trust this folder?"), null);
});

test("runner: an unknown screen is reported by its first lines", () => {
  const s = "\n  Choose the credential to use:\n  1. account-a\n\n  2. account-b\n";
  assert.equal(firstLines(s), "Choose the credential to use: | 1. account-a | 2. account-b");
  assert.equal(firstLines(s, 8, 6), "Choose");
});

test("runner: the auto-mode notice is awaited only when it can still show", () => {
  assert.equal(autoModeNoticePossible("auto", null), true);
  assert.equal(autoModeNoticePossible(undefined, '{"hasCompletedOnboarding":true}'), true);
  assert.equal(autoModeNoticePossible("auto", "not json"), true);
  assert.equal(autoModeNoticePossible("auto", '{"hasSeenAutoModeEntryWarning":true}'), false);
  assert.equal(autoModeNoticePossible("default", null), false);
});

async function withPane(name: string, seed: string, body: (target: string) => Promise<void>): Promise<void> {
  await tmuxRun(["kill-session", "-t", name]);
  const r = await tmuxRun(["new-session", "-d", "-s", name, "cat"]);
  assert.equal(r.code, 0, r.stderr);
  const target = `${name}:0`;
  try {
    if (seed) await tmuxRun(["send-keys", "-t", target, seed]);
    await sleep(150);
    await body(target);
  } finally {
    await tmuxRun(["kill-session", "-t", name]);
  }
}

test("runner: not logged in ends the readiness wait at once with its named error", async () => {
  await withPane("nucleus-ts-runner-nli", "❯ \n  Not logged in · Please run /login\n⏵⏵ auto mode on\n", async (target) => {
    const t = Date.now();
    await assert.rejects(waitForTuiReady(target, 20_000), (e: unknown) => e instanceof StartError && e.reason === "not-logged-in");
    assert.ok(Date.now() - t < 5_000);
  });
});

test("runner: an unknown screen fails at the timeout as not-ready with the screen's first lines", async () => {
  await withPane("nucleus-ts-runner-unk", "Choose the credential to use:\n  1. account-a\n  2. account-b\n", async (target) => {
    await assert.rejects(waitForTuiReady(target, 800), (e: unknown) => {
      assert.ok(e instanceof StartError);
      assert.equal(e.reason, "not-ready");
      assert.match(e.message, /did not become ready/);
      assert.match(e.message, /Choose the credential to use: \| 1\. account-a \| 2\. account-b/);
      return true;
    });
  });
});

test("runner: the auto-mode notice is waited out without a key, and bounded", async () => {
  const ready = "❯ \n⏵⏵ auto mode on (shift+tab to cycle)\n";
  await withPane("nucleus-ts-runner-auto", ready, async (target) => {
    // The notice arrives 1 s after the wait starts.
    const painter = (async () => {
      await sleep(1_000);
      await tmuxRun(["send-keys", "-t", target, "Auto mode lets Claude handle permission prompts automatically — Claude checks each tool call.\n"]);
    })();
    const t = Date.now();
    assert.equal(await waitOutAutoModeNotice(target, 5_000, 500, 10_000), true);
    assert.ok(Date.now() - t >= 1_400, `${Date.now() - t}`);
    await painter;
  });
  await withPane("nucleus-ts-runner-auto2", ready, async (target) => {
    const t = Date.now();
    assert.equal(await waitOutAutoModeNotice(target, 700, 500, 10_000), false);
    assert.ok(Date.now() - t < 3_000);
  });
});

// ── USER and LOGNAME ─────────────────────────────────────────────────────

test("runner: USER and LOGNAME come from the account database when missing, never over a set value", () => {
  const name = accountName();
  assert.ok(name && name.length > 0);
  assert.equal(name, os.userInfo().username);
  assert.deepEqual(missingAccountVars(() => undefined, "acct"), { USER: "acct", LOGNAME: "acct" });
  assert.deepEqual(missingAccountVars((k) => (k === "USER" ? "" : "x"), "acct"), { USER: "acct" });
  assert.deepEqual(missingAccountVars(() => "someone-else", "acct"), {});
  assert.deepEqual(missingInTmuxListing("HOME=/h\nUSERNAME=x\n-LOGNAME\n", "acct"), { USER: "acct", LOGNAME: "acct" });
  const root = tmp("nucleus-runner-");
  const opts: SpawnOptions = { workspaceRoot: root, tmuxSession: "t", env: { USER: "caller" } };
  const env = launchEnvWith(opts, { USER: "acct", LOGNAME: "acct" });
  assert.equal(env.USER, "caller");
  assert.equal(env.LOGNAME, "acct");
  const real = launchEnv({ workspaceRoot: root, tmuxSession: "t" });
  for (const v of ["USER", "LOGNAME"]) {
    if (process.env[v]) assert.equal(real[v], undefined, v);
    else assert.equal(real[v], name, v);
  }
});

test("runner: a tmux server started without USER gets it, and later windows carry it", async () => {
  const sock = `nucleus-ts-runner-env-${process.pid}`;
  const server = ["-L", sock, "-f", "/dev/null"];
  const env = { ...process.env };
  delete env.USER;
  delete env.LOGNAME;
  const r = await tmuxRun([...server, "new-session", "-d", "-s", "s", "sleep 60"], env);
  assert.equal(r.code, 0, r.stderr);
  try {
    const show = async (v: string) => (await tmuxRun([...server, "show-environment", "-g", v])).stdout.trim();
    assert.ok(!(await show("USER")).startsWith("USER="), "the test server must start without USER");
    const name = accountName()!;
    await ensureTmuxAccountEnv(server, name);
    assert.equal(await show("USER"), `USER=${name}`);
    assert.equal(await show("LOGNAME"), `LOGNAME=${name}`);
    const dir = tmp("nucleus-runner-env-");
    const file = path.join(dir, "user");
    await tmuxRun([...server, "new-window", "-t", "s", `printf '%s' "$USER" > '${file}'; sleep 5`]);
    let got = "";
    for (let i = 0; i < 50 && !got; i++) {
      try {
        got = fs.readFileSync(file, "utf8");
      } catch {
        // not yet
      }
      if (!got) await sleep(100);
    }
    assert.equal(got, name);
  } finally {
    await tmuxRun([...server, "kill-server"]);
  }
});

// ── the runner table and the byte-identical live start ───────────────────

test("runner: sessions start through the runner table; claude-code is the only bot runner", () => {
  assert.deepEqual(Object.keys(RUNNERS), ["claude-code"]);
  assert.equal(RUNNERS["claude-code"].id, "claude-code");
});

/** buildClaudeArgs as it was before package "runner" (copied from bb0b84fd). */
function previousArgs(opts: SpawnOptions, sessionId: string, resuming: boolean, modelOverride: string | undefined): string[] {
  const args: string[] = resuming ? ["--resume", sessionId] : ["--session-id", sessionId];
  if (modelOverride) args.push("--model", modelOverride);
  if (opts.permissionMode) args.push("--permission-mode", opts.permissionMode);
  if (opts.appendSystemPrompt) args.push("--append-system-prompt", opts.appendSystemPrompt);
  args.push("--settings", sandboxSettings(opts.workspaceRoot, opts.sandboxProfile ?? "agentic"));
  for (const d of addDirsWithPrivateSkills(opts.workspaceRoot, opts.addDirs)) args.push("--add-dir", d);
  const disallowed = sessionDenyRules(opts.disallowedTools, opts.workspaceRoot);
  if (disallowed.length) args.push("--disallowed-tools", disallowed.join(" "));
  const allowed = sessionAllowedTools(opts.allowedTools, sessionTestRoot(opts.workspaceRoot) !== null);
  if (allowed.length) args.push("--allowed-tools", allowed.join(" "));
  return args;
}

/** launchEnv as it was before package "runner". */
function previousEnv(opts: SpawnOptions): Record<string, string> {
  const env: Record<string, string> = { ...(opts.env ?? {}) };
  if (opts.agentLabel && env.NUCLEUS_AGENT === undefined) env.NUCLEUS_AGENT = opts.agentLabel;
  if (env.NUCLEUS_SESSION === undefined) env.NUCLEUS_SESSION = opts.sessionKind ?? "agent";
  Object.assign(env, sessionConfigEnv(opts.workspaceRoot));
  return env;
}

function shellQuote(s: string): string {
  return `'${s.replace(/'/g, `'\\''`)}'`;
}

/** The new-window arguments launchWindow built before package "runner". */
function previousNewWindow(opts: SpawnOptions, sessionId: string, resuming: boolean, windowName: string, modelOverride: string | undefined): string[] {
  const args = previousArgs(opts, sessionId, resuming, modelOverride);
  const inner = `cd ${shellQuote(opts.workspaceRoot)} && ${envPrefix(previousEnv(opts))}claude ${args.map(shellQuote).join(" ")}`;
  return ["new-window", "-t", opts.tmuxSession, "-n", windowName, "-P", "-F", "#{window_id}", inner];
}

test("runner: a live session's arguments, environment and tmux new-window are byte-identical to before", () => {
  const root = tmp("nucleus-runner-live-");
  fs.writeFileSync(path.join(root, "nucleus.toml"), "[instance]\ntest = false\n");
  fs.mkdirSync(path.join(root, ".nucleus"));
  const base: SpawnOptions = { workspaceRoot: root, tmuxSession: "nucleus-whatsapp", addDirs: [path.join(root, "extra")] };
  const full: SpawnOptions = {
    ...base,
    permissionMode: "auto",
    appendSystemPrompt: "persona with 'quotes'",
    disallowedTools: ["Bash(rm *)", "Skill(x)"],
    allowedTools: ["mcp__playwright__browser_navigate", "Bash(nucleus tasks:*)"],
    agentLabel: "whatsapp",
    env: { CLAUDE_CONFIG_DIR: "/home/u/.claude-work", NUCLEUS_TASK_SCOPE: "s" },
    sessionKind: "chat",
    sandboxProfile: "agentic",
  };
  const cases: SpawnOptions[] = [base, full, { ...full, sessionKind: undefined, env: { NUCLEUS_SESSION: "job" } }, { ...full, addDirs: [path.join(root, ".nucleus")] }];
  for (const [i, c] of cases.entries()) {
    for (const resuming of [false, true]) {
      for (const model of [undefined, "claude-x"]) {
        assert.deepEqual(buildClaudeArgs(c, "sid", resuming, model), previousArgs(c, "sid", resuming, model), `case ${i}`);
        // A process that has USER and LOGNAME adds nothing.
        const env = launchEnvWith(c, {});
        assert.deepEqual(env, previousEnv(c), `case ${i}`);
        assert.deepEqual(newWindowArgs(c, "sid", resuming, "win", model, env), previousNewWindow(c, "sid", resuming, "win", model), `case ${i}`);
      }
    }
  }
  // The model parameter reaches --model; the fallback retry's model wins.
  assert.deepEqual(buildClaudeArgs({ ...base, model: "m-a" }, "sid", false, undefined).slice(2, 4), ["--model", "m-a"]);
  assert.deepEqual(buildClaudeArgs({ ...base, model: "m-a" }, "sid", false, "fb").slice(2, 4), ["--model", "fb"]);
});
