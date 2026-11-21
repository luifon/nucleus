// Package S3: the bot's send gate decides every shared permit case as the
// Rust gate does (core/fixtures/swarm-permit-cases.json,
// core/src/swarm/permit_cases.rs), and it caches nothing.

import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { ANSWER_FILE, OUTAGE_FILE, PROMISE_FILE, decideWith, longActPath, permit, readSettings } from "./swarm_gate.js";

interface Case {
  name: string;
  settings: {
    enabled: boolean;
    decider_key: string;
    node: string;
    test: boolean;
    send_margin: string;
    act_max: string;
    promise_for: string;
    promise_grace: string;
    outage_path: boolean;
  };
  files: { answer: string | null; promise: string | null; outage: string | null };
  clock: { now_ms: number; boot_id: string | null };
  action: { max_ms: number; long_key: string | null };
  expect: { granted: boolean; refusal: string | null; deadline_ms: number | null };
}

const CASES = path.resolve(import.meta.dirname, "../../../core/fixtures/swarm-permit-cases.json");

/** permit_cases::toml_of */
function tomlOf(s: Case["settings"]): string {
  return (
    `[swarm]\nenabled = ${s.enabled}\ndecider_key = "${s.decider_key}"\ninternet_probe = "127.0.0.1:9"\n` +
    `send_margin = "${s.send_margin}"\nact_max = "${s.act_max}"\npromise_for = "${s.promise_for}"\n` +
    `promise_grace = "${s.promise_grace}"\noutage_path = ${s.outage_path}\n[nodes]\nname = "${s.node}"\n[instance]\ntest = ${s.test}\n`
  );
}

function workspace(c: Case): string {
  const ws = fs.mkdtempSync(path.join(os.tmpdir(), "swarm-gate-"));
  fs.writeFileSync(path.join(ws, "nucleus.toml"), tomlOf(c.settings));
  fs.mkdirSync(path.join(ws, "memory/swarm"), { recursive: true });
  for (const [f, t] of [[ANSWER_FILE, c.files.answer], [PROMISE_FILE, c.files.promise], [OUTAGE_FILE, c.files.outage]] as const) {
    if (t !== null) fs.writeFileSync(path.join(ws, f), t);
  }
  return ws;
}

test("the bot's gate decides every shared permit case as the Rust gate does", async () => {
  const cases = (JSON.parse(fs.readFileSync(CASES, "utf8")) as { cases: Case[] }).cases;
  assert.ok(cases.length >= 25, String(cases.length));
  for (const c of cases) {
    const ws = workspace(c);
    try {
      const clock = { nowMs: c.clock.now_ms, bootId: c.clock.boot_id };
      const d = c.settings.enabled
        ? decideWith(ws, readSettings(ws)!, clock, c.action.max_ms, c.action.long_key)
        : await permit(ws, async () => clock, c.action.max_ms, c.action.long_key);
      const got = d.granted
        ? { granted: true, refusal: null, deadline_ms: d.deadlineMs }
        : { granted: false, refusal: d.refusal, deadline_ms: null };
      assert.deepEqual(got, c.expect, c.name);
    } finally {
      fs.rmSync(ws, { recursive: true, force: true });
    }
  }
});

test("a long act's request is written when the answer is short and removed when the act ends", () => {
  const cases = (JSON.parse(fs.readFileSync(CASES, "utf8")) as { cases: Case[] }).cases;
  const pending = cases.find((c) => c.expect.refusal === "long-answer-pending")!;
  const ws = workspace(pending);
  const clock = { nowMs: pending.clock.now_ms, bootId: pending.clock.boot_id };
  const d = decideWith(ws, readSettings(ws)!, clock, pending.action.max_ms, pending.action.long_key);
  assert.equal(d.granted, false);
  const file = longActPath(ws, pending.action.long_key!);
  const req = JSON.parse(fs.readFileSync(file, "utf8"));
  assert.equal(req.boot_id, "boot-1");
  assert.equal(req.want_validity_ms, pending.action.max_ms + 5_000 + 5_000 + 3_000, "the maximum plus the margin, one report and one request");
  const granted = cases.find((c) => c.expect.granted && c.action.long_key !== null)!;
  const ws2 = workspace(granted);
  const p = decideWith(ws2, readSettings(ws2)!, { nowMs: granted.clock.now_ms, bootId: granted.clock.boot_id }, granted.action.max_ms, granted.action.long_key);
  assert.ok(p.granted);
  fs.mkdirSync(path.dirname(longActPath(ws2, granted.action.long_key!)), { recursive: true });
  fs.writeFileSync(longActPath(ws2, granted.action.long_key!), "{}");
  p.release();
  assert.equal(fs.existsSync(longActPath(ws2, granted.action.long_key!)), false);
  fs.rmSync(ws, { recursive: true, force: true });
  fs.rmSync(ws2, { recursive: true, force: true });
});

test("nothing is cached: a removed answer refuses the next call; a missing nucleus.toml allows", async () => {
  const cases = (JSON.parse(fs.readFileSync(CASES, "utf8")) as { cases: Case[] }).cases;
  const ok = cases.find((c) => c.name.startsWith("primary with validity left"))!;
  const ws = workspace(ok);
  const clock = async () => ({ nowMs: ok.clock.now_ms, bootId: ok.clock.boot_id });
  assert.equal((await permit(ws, clock, 20_000)).granted, true);
  fs.rmSync(path.join(ws, ANSWER_FILE));
  const second = await permit(ws, clock, 20_000);
  assert.equal(second.granted, false);
  assert.equal(second.granted === false && second.refusal, "no-answer");
  fs.writeFileSync(path.join(ws, ANSWER_FILE), "{");
  const third = await permit(ws, clock, 20_000);
  assert.equal(third.granted === false && third.refusal, "unreadable");
  let asked = 0;
  const off = fs.mkdtempSync(path.join(os.tmpdir(), "swarm-off-"));
  const d = await permit(off, async () => { asked++; return { nowMs: 0, bootId: null }; }, 20_000);
  assert.deepEqual([d.granted, d.granted && d.deadlineMs, asked], [true, null, 0], "swarm off: allowed, the clock is not read");
  fs.writeFileSync(path.join(off, "nucleus.toml"), "[swarm\n");
  const bad = await permit(off, async () => ({ nowMs: 0, bootId: null }), 20_000);
  assert.equal(bad.granted === false && bad.refusal, "settings");
  fs.rmSync(ws, { recursive: true, force: true });
  fs.rmSync(off, { recursive: true, force: true });
});

test("a script with its own connection runs only on the primary with the bot stopped (D-S9.3)", async () => {
  const { scriptGate } = await import("./swarm_gate.js");
  const { tryDeviceGuard } = await import("./device_guard.js");
  const cases = (JSON.parse(fs.readFileSync(CASES, "utf8")) as { cases: Case[] }).cases;
  const ok = cases.find((c) => c.name.startsWith("primary with validity left"))!;
  const ws = workspace(ok);
  const clock = async () => ({ nowMs: ok.clock.now_ms, bootId: ok.clock.boot_id });
  assert.deepEqual(await scriptGate(ws, clock, 1_000_000), { maxMs: 40_000 }, "primary, no beat: allowed for act_max");
  fs.mkdirSync(path.join(ws, "memory/swarm/beats"), { recursive: true });
  fs.writeFileSync(path.join(ws, "memory/swarm/beats/whatsapp"), String(1_000_000 - 30_000));
  const running = tryDeviceGuard(ws,"bot")!;
  const busy = await scriptGate(ws, clock, 1_000_000);
  assert.ok("refused" in busy && /bot is running/.test(busy.refused));
  running.release();
  fs.writeFileSync(path.join(ws, "memory/swarm/beats/whatsapp"), String(1_000_000 - 200_000));
  assert.deepEqual(await scriptGate(ws, clock, 1_000_000), { maxMs: 40_000 }, "a released process lock: the stopped bot is immediately available");
  fs.rmSync(path.join(ws, ANSWER_FILE));
  const worker = await scriptGate(ws, clock, 1_000_000);
  assert.ok("refused" in worker && /no-answer/.test(worker.refused), "no permit: refused");
  const off = fs.mkdtempSync(path.join(os.tmpdir(), "swarm-off-"));
  assert.deepEqual(await scriptGate(off, clock), { maxMs: null }, "swarm off: as before");
  fs.rmSync(ws, { recursive: true, force: true });
  fs.rmSync(off, { recursive: true, force: true });
});

test("a session start or prompt that waits throws SendGateWaits before anything runs", async () => {
  const { requirePermit, SendGateWaits } = await import("./swarm_gate.js");
  const cases = (JSON.parse(fs.readFileSync(CASES, "utf8")) as { cases: Case[] }).cases;
  const other = cases.find((c) => c.expect.refusal === "names-other")!;
  const ws = workspace(other);
  const clock = async () => ({ nowMs: other.clock.now_ms, bootId: other.clock.boot_id });
  await assert.rejects(requirePermit(ws, 10_000, clock), (e: unknown) => e instanceof SendGateWaits && e.refusal === "names-other");
  const off = fs.mkdtempSync(path.join(os.tmpdir(), "swarm-off-"));
  const p = await requirePermit(off, 10_000, async () => ({ nowMs: 0, bootId: null }));
  assert.equal(p.maxMs, 10_000);
  fs.rmSync(ws, { recursive: true, force: true });
  fs.rmSync(off, { recursive: true, force: true });
});
