// The test instance (ADR-049 §6 step 2) and the fixes of its review
// (docs/ADR-049-implementation-notes.md, F1–F10).

import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import { ChatSessionStore, OutboundQueueStore } from "./db.js";
import { OutboundDrain } from "./outbound_drain.js";
import { buildRules } from "./secret_filter.js";
import { buildClaudeArgs, launchEnv, sessionConfigEnv, transcriptPathFor } from "./claude_session.js";
import { loadConfig } from "./config.js";
import { botTransport, fileSender, outboundFilePath, type FileLine } from "./file_transport.js";
import {
  CONNECTOR_DENY,
  MCP_DENY,
  DEFAULT_PREFIX,
  markedTest,
  prefixProblem,
  resolveInstance,
  tmuxTmpdir,
  withConnectorDeny,
} from "./instance.js";

/** The send gate with `[swarm]` off (package S3). */
const GATE_OPEN = async (maxMs: number) => ({ granted: true as const, maxMs, deadlineMs: null, release() {} });

const CHAT = "5511999999999@s.whatsapp.net";
const PREFIX = "test.whatsapp-copy";

function tmp(prefix: string): string {
  return fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), prefix)));
}

function marked(dir: string, testValue: boolean): void {
  fs.writeFileSync(path.join(dir, "nucleus.toml"), `[instance]\ntest = ${testValue}\n`);
}

function denyValue(args: string[]): string | undefined {
  const i = args.indexOf("--disallowed-tools");
  return i >= 0 ? args[i + 1] : undefined;
}

/** A workspace loadConfig can read: a persona file and its env value. */
function botRoot(prefix: string, toml: string | null): string {
  process.env.NUCLEUS_USER_NAME ??= "Test";
  process.env.NUCLEUS_PERSONA_WHATSAPP ??= "test-persona";
  const dir = tmp(prefix);
  fs.mkdirSync(path.join(dir, "personas"));
  fs.writeFileSync(path.join(dir, "personas", "test-persona.md"), "persona\n");
  if (toml !== null) fs.writeFileSync(path.join(dir, "nucleus.toml"), toml);
  return dir;
}

function lines(file: string): FileLine[] {
  return fs.readFileSync(file, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l) as FileLine);
}

// ── F1: one decision in both languages ───────────────────────────────────

const CASES = JSON.parse(
  fs.readFileSync(path.join(import.meta.dirname, "..", "..", "..", "core", "fixtures", "instance-marker-cases.json"), "utf8"),
) as { cases: { name: string; text?: string; missing?: boolean; unreadable?: boolean; test: boolean }[] };

test("F1: the marker cases shared with Rust give the same answer here", () => {
  assert.ok(CASES.cases.length >= 20);
  for (const c of CASES.cases) {
    const dir = tmp("nucleus-marker-");
    if (c.unreadable) fs.mkdirSync(path.join(dir, "nucleus.toml"));
    else if (!c.missing) fs.writeFileSync(path.join(dir, "nucleus.toml"), c.text ?? "");
    assert.equal(markedTest(dir), c.test, `case ${JSON.stringify(c.name)}`);
  }
});

test("F1: the bot's config decides like the marker", () => {
  for (const c of CASES.cases.filter((c) => c.text !== undefined)) {
    const dir = botRoot("nucleus-config-", c.text!);
    assert.equal(loadConfig(dir, false).testInstance, c.test, `case ${JSON.stringify(c.name)}`);
  }
});

// ── connector deny rule ───────────────────────────────────────────────────

test("test instance: the connector deny rule is added once", () => {
  assert.deepEqual(withConnectorDeny(["WebFetch"], false), ["WebFetch"]);
  assert.deepEqual(withConnectorDeny(["WebFetch"], true), ["WebFetch", CONNECTOR_DENY, MCP_DENY]);
  assert.deepEqual(withConnectorDeny(["WebFetch", CONNECTOR_DENY, MCP_DENY], true), ["WebFetch", CONNECTOR_DENY, MCP_DENY]);
  assert.equal(CONNECTOR_DENY, "mcp__claude_ai_*");
});

test("test instance: every session starts with --disallowed-tools mcp__claude_ai_*", () => {
  const root = tmp("nucleus-instance-");
  marked(root, true);
  for (const resuming of [false, true]) {
    const args = buildClaudeArgs({ workspaceRoot: root, tmuxSession: "t", disallowedTools: ["WebFetch"] }, "sid", resuming, undefined);
    assert.equal(denyValue(args), `WebFetch ${CONNECTOR_DENY} ${MCP_DENY}`, `resuming=${resuming}`);
  }
  // A quoted table name counts too (F1).
  fs.writeFileSync(path.join(root, "nucleus.toml"), '["instance"]\ntest = true\n');
  assert.equal(denyValue(buildClaudeArgs({ workspaceRoot: root, tmuxSession: "t" }, "sid", false, undefined)), `${CONNECTOR_DENY} ${MCP_DENY}`);
});

test("outside a test instance a session keeps its own deny rules", () => {
  const root = tmp("nucleus-instance-");
  marked(root, false);
  assert.equal(denyValue(buildClaudeArgs({ workspaceRoot: root, tmuxSession: "t" }, "sid", false, undefined)), undefined);
  assert.equal(
    denyValue(buildClaudeArgs({ workspaceRoot: root, tmuxSession: "t", disallowedTools: ["WebFetch"] }, "sid", false, undefined)),
    "WebFetch",
  );
});

// ── F2 and F7: the roots and the machine-wide names ──────────────────────

test("F2: a script started in a test checkout refuses a live NUCLEUS_WORKSPACE_ROOT, and the other way round", () => {
  const t = tmp("nucleus-t-");
  const l = tmp("nucleus-l-");
  marked(t, true);
  marked(l, false);
  const env1: NodeJS.ProcessEnv = { NUCLEUS_WORKSPACE_ROOT: l, NUCLEUS_LAUNCHD_PREFIX: PREFIX };
  const r1 = resolveInstance(t, t, env1);
  assert.equal(r1.ok, false);
  assert.match((r1 as { reason: string }).reason, /never mixes/);
  // The working folder alone (checkout elsewhere) is a start root too.
  const r2 = resolveInstance(l, path.join(t), { NUCLEUS_WORKSPACE_ROOT: l });
  assert.equal(r2.ok, false);
  const r3 = resolveInstance(l, l, { NUCLEUS_WORKSPACE_ROOT: t, NUCLEUS_LAUNCHD_PREFIX: PREFIX });
  assert.equal(r3.ok, false);
  // One kind: admitted, live and test.
  const live = resolveInstance(l, l, {});
  assert.ok(live.ok && !live.instance.test);
});

test("F7: a test instance needs its own prefix and gets its own tmux server", () => {
  const t = tmp("nucleus-t-");
  marked(t, true);
  for (const p of [undefined, DEFAULT_PREFIX, "nucleus-test", "dev.nucleus.x"]) {
    const env: NodeJS.ProcessEnv = p === undefined ? {} : { NUCLEUS_LAUNCHD_PREFIX: p };
    assert.equal(resolveInstance(t, t, env).ok, false, `prefix ${p}`);
  }
  assert.equal(prefixProblem(PREFIX), null);
  const env: NodeJS.ProcessEnv = { NUCLEUS_LAUNCHD_PREFIX: PREFIX, TMUX: "/tmp/tmux-1/default,1,0" };
  const r = resolveInstance(t, t, env);
  assert.ok(r.ok && r.instance.test);
  assert.equal(env.TMUX_TMPDIR, tmuxTmpdir(PREFIX));
  assert.equal(env.TMUX, undefined);
  assert.equal(fs.statSync(tmuxTmpdir(PREFIX)).mode & 0o777, 0o700);
  fs.rmSync(tmuxTmpdir(PREFIX), { recursive: true, force: true });
  // A live instance keeps the shared tmux server.
  const l = tmp("nucleus-l-");
  const liveEnv: NodeJS.ProcessEnv = { TMUX: "x" };
  assert.ok(resolveInstance(l, l, liveEnv).ok);
  assert.equal(liveEnv.TMUX, "x");
  assert.equal(liveEnv.TMUX_TMPDIR, undefined);
});

// ── the file transport: F6, F9, F10 ──────────────────────────────────────

function fileDrain(root: string, opts: { failMarkSentOnce?: boolean } = {}) {
  const dbPath = path.join(root, "memory", "whatsapp.db");
  fs.mkdirSync(path.dirname(dbPath), { recursive: true });
  new ChatSessionStore(dbPath);
  const store = new OutboundQueueStore(dbPath);
  if (opts.failMarkSentOnce) {
    const real = store.markSent.bind(store);
    let failed = false;
    store.markSent = (...a: Parameters<OutboundQueueStore["markSent"]>) => {
      if (!failed) {
        failed = true;
        throw new Error("synthetic: database write failed");
      }
      return real(...a);
    };
  }
  let ids = 0;
  const drain = new OutboundDrain({
    store,
    resolveTarget: (t) => (t === CHAT ? t : null),
    send: fileSender(outboundFilePath(root), () => new Date("2026-11-18T12:00:00Z")),
    fileMode: true,
    newMessageId: () => `ID${++ids}`,
    gate: GATE_OPEN,
    rules: () => buildRules("", "", "/nonexistent-home"),
    withheldNote: "({count} withheld)",
    mediaMaxBytes: 1024,
    log: { info() {}, warn() {}, error() {} },
    fatal: async (m) => {
      throw new Error(m);
    },
  });
  drain.linkUp();
  return { store, drain, dbPath };
}

test("test instance: a queued message ends in the file and is marked sent", async () => {
  const root = tmp("nucleus-instance-");
  const { store, drain } = fileDrain(root);
  const id = store.enqueue({ target: CHAT, body: "reminder: test body", source: "reminder" });
  await drain.tick();
  assert.equal(store.status(id), "sent");
  assert.deepEqual(lines(outboundFilePath(root)), [
    { time: "2026-11-18T12:00:00.000Z", id, target: CHAT, jid: CHAT, kind: "text", source: "reminder", body: "reminder: test body", msgId: "ID1" },
  ]);
  await drain.tick();
  assert.equal(lines(outboundFilePath(root)).length, 1);
});

test("F6: file mode never deletes or reads a copied row's media file outside the root", async () => {
  const root = tmp("nucleus-instance-");
  const outside = tmp("nucleus-live-");
  const media = path.join(outside, "real-media.txt");
  fs.writeFileSync(media, "x".repeat(4096)); // also over mediaMaxBytes
  const { store, drain } = fileDrain(root);
  const id = store.enqueue({ target: CHAT, body: "a document", source: "doc", kind: "document", mediaPath: media, filename: "m.txt" });
  const gone = store.enqueue({ target: CHAT, body: "missing", source: "doc", kind: "image", mediaPath: path.join(outside, "missing.png") });
  await drain.tick();
  assert.equal(store.status(id), "sent");
  assert.equal(store.status(gone), "sent");
  assert.ok(fs.existsSync(media), "the file outside the root still exists");
  const l = lines(outboundFilePath(root));
  assert.equal(l[0].mediaPath, media);
  assert.equal(l[0].kind, "document");
});

test("F9: a row appended but not marked sent is not appended again at its retry", async () => {
  const root = tmp("nucleus-instance-");
  const first = fileDrain(root, { failMarkSentOnce: true });
  const id = first.store.enqueue({ target: CHAT, body: "once", source: "reminder" });
  await first.drain.tick().catch(() => {});
  assert.equal(lines(outboundFilePath(root)).length, 1);
  assert.notEqual(first.store.status(id), "sent");
  // The grace period passes; a restarted bot (new sender, new drain) retries.
  const db = new DatabaseSync(first.dbPath);
  db.prepare("UPDATE outbound_queue SET in_flight_at = '2000-01-01T00:00:00.000Z' WHERE id = ?").run(id);
  db.close();
  const second = fileDrain(root);
  await second.drain.tick();
  assert.equal(second.store.status(id), "sent");
  assert.equal(lines(outboundFilePath(root)).length, 1, "one line for the row");
});

test("F10: the bot's transport comes from its config: a test instance writes the file and never connects", async () => {
  for (const text of ["[instance]\ntest = true\n", "instance.test = true\n", "[instance\ntest = true\n"]) {
    const root = botRoot("nucleus-bot-", text);
    const config = loadConfig(root, false);
    let connects = 0;
    let liveSends = 0;
    const t = botTransport(config, {
      send: async () => {
        liveSends += 1;
        throw new Error("a socket send");
      },
      connect: async () => {
        connects += 1;
      },
    });
    assert.equal(t.mode, "file", text);
    let fileModeStarted = 0;
    await t.start(() => {
      fileModeStarted += 1;
    });
    const row = { id: 7, target: CHAT, body: "b", source: "s", enqueuedAt: "", attempts: 0, kind: "text" as const, mediaPath: null, mimetype: null, filename: null, quotedJson: null, msgId: "M1" };
    await t.send(CHAT, { text: "b" }, { messageId: "M1" }, row);
    assert.deepEqual([connects, liveSends, fileModeStarted], [0, 0, 1], text);
    assert.equal(lines(t.outboundFile).length, 1);
  }
  // A live config connects.
  const live = botRoot("nucleus-bot-", "[instance]\ntest = false\n");
  let connects = 0;
  const t = botTransport(loadConfig(live, false), { send: async () => undefined, connect: async () => void (connects += 1) });
  assert.equal(t.mode, "whatsapp");
  await t.start(() => assert.fail("file mode in a live instance"));
  assert.equal(connects, 1);
});

// ── ADR-049 package 2 ────────────────────────────────────────────────────

test("package 2, change 4: a test instance's session denies every MCP tool and allows none", () => {
  const root = tmp("nucleus-instance-");
  marked(root, true);
  const args = buildClaudeArgs(
    { workspaceRoot: root, tmuxSession: "t", allowedTools: ["mcp__playwright__browser_navigate", "Bash(nucleus tasks:*)"] },
    "sid",
    false,
    undefined,
  );
  assert.ok(denyValue(args)!.split(" ").includes("mcp__*"));
  assert.equal(args[args.indexOf("--allowed-tools") + 1], "Bash(nucleus tasks:*)");
  const live = tmp("nucleus-instance-");
  marked(live, false);
  const liveArgs = buildClaudeArgs(
    { workspaceRoot: live, tmuxSession: "t", allowedTools: ["mcp__playwright__browser_navigate"] },
    "sid",
    false,
    undefined,
  );
  assert.equal(liveArgs[liveArgs.indexOf("--allowed-tools") + 1], "mcp__playwright__browser_navigate");
});

test("package 2, change 5: a test instance's session gets its own CLAUDE_CONFIG_DIR and transcripts there", () => {
  const root = tmp("nucleus-instance-");
  marked(root, true);
  const env = sessionConfigEnv(root);
  assert.equal(env.CLAUDE_CONFIG_DIR, path.join(root, "claude-config"));
  assert.equal(fs.statSync(env.CLAUDE_CONFIG_DIR).mode & 0o777, 0o700);
  assert.ok(transcriptPathFor(root, "sid").startsWith(path.join(root, "claude-config", "projects") + path.sep));
  const live = tmp("nucleus-instance-");
  marked(live, false);
  assert.deepEqual(sessionConfigEnv(live), {});
  assert.ok(transcriptPathFor(live, "sid").startsWith(path.join(os.homedir(), ".claude", "projects") + path.sep));
});

test("package 2 fix round, P2-10: the launch environment carries the config folder in a test instance only", () => {
  const root = tmp("nucleus-instance-");
  marked(root, true);
  const env = launchEnv({ workspaceRoot: root, tmuxSession: "t", env: { CLAUDE_CONFIG_DIR: "/elsewhere" }, agentLabel: "whatsapp" });
  assert.equal(env.CLAUDE_CONFIG_DIR, path.join(root, "claude-config"));
  const live = tmp("nucleus-instance-");
  marked(live, false);
  assert.deepEqual(launchEnv({ workspaceRoot: live, tmuxSession: "t", env: { CLAUDE_CONFIG_DIR: "/home/u/.claude-work" }, agentLabel: "whatsapp" }), {
    CLAUDE_CONFIG_DIR: "/home/u/.claude-work",
    NUCLEUS_AGENT: "whatsapp",
    NUCLEUS_SESSION: "agent",
    // Review of the first real run: no Nucleus session updates the program.
    DISABLE_AUTOUPDATER: "1",
  });
});
