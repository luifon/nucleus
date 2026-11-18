// The test instance (ADR-049 §6 step 2): the connector deny rule on every
// session, the file transport, and that a test instance opens no socket.

import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { ChatSessionStore, OutboundQueueStore } from "./db.js";
import { OutboundDrain } from "./outbound_drain.js";
import { buildRules } from "./secret_filter.js";
import { buildClaudeArgs } from "./claude_session.js";
import { fileSender, outboundFilePath, type FileLine } from "./file_transport.js";
import { CONNECTOR_DENY, markedTest, markedTestText, startTransport, withConnectorDeny } from "./instance.js";

const CHAT = "5511999999999@s.whatsapp.net";

function tmp(prefix: string): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix));
}

function denyValue(args: string[]): string | undefined {
  const i = args.indexOf("--disallowed-tools");
  return i >= 0 ? args[i + 1] : undefined;
}

test("test instance: the marker is read from nucleus.toml", () => {
  assert.equal(markedTestText("[claude]\nbinary = \"claude\"\n"), false);
  assert.equal(markedTestText("[instance]\ntest = false\n"), false);
  assert.equal(markedTestText("[instance]\ntest = true\n"), true);
  assert.equal(markedTestText("[instance]\ntest = \"yes\"\n"), true, "a broken value counts as a test instance");
  const dir = tmp("nucleus-instance-");
  assert.equal(markedTest(dir), false, "no nucleus.toml");
  fs.writeFileSync(path.join(dir, "nucleus.toml"), "[instance]\ntest = true\n");
  assert.equal(markedTest(dir), true);
});

test("test instance: the connector deny rule is added once", () => {
  assert.deepEqual(withConnectorDeny(["WebFetch"], false), ["WebFetch"]);
  assert.deepEqual(withConnectorDeny(["WebFetch"], true), ["WebFetch", CONNECTOR_DENY]);
  assert.deepEqual(withConnectorDeny(["WebFetch", CONNECTOR_DENY], true), ["WebFetch", CONNECTOR_DENY]);
  assert.equal(CONNECTOR_DENY, "mcp__claude_ai_*");
});

test("test instance: every session starts with --disallowed-tools mcp__claude_ai_*", () => {
  const root = tmp("nucleus-instance-");
  fs.writeFileSync(path.join(root, "nucleus.toml"), "[instance]\ntest = true\n");
  for (const resuming of [false, true]) {
    const args = buildClaudeArgs({ workspaceRoot: root, tmuxSession: "t", disallowedTools: ["WebFetch"] }, "sid", resuming, undefined);
    assert.equal(denyValue(args), `WebFetch ${CONNECTOR_DENY}`, `resuming=${resuming}`);
  }
  // A caller that passes no deny rules still gets it.
  const args = buildClaudeArgs({ workspaceRoot: root, tmuxSession: "t" }, "sid", false, undefined);
  assert.equal(denyValue(args), CONNECTOR_DENY);
});

test("outside a test instance a session keeps its own deny rules", () => {
  const root = tmp("nucleus-instance-");
  fs.writeFileSync(path.join(root, "nucleus.toml"), "[instance]\ntest = false\n");
  assert.equal(denyValue(buildClaudeArgs({ workspaceRoot: root, tmuxSession: "t" }, "sid", false, undefined)), undefined);
  assert.equal(
    denyValue(buildClaudeArgs({ workspaceRoot: root, tmuxSession: "t", disallowedTools: ["WebFetch"] }, "sid", false, undefined)),
    "WebFetch",
  );
});

test("test instance: the transport is the file and no connection is opened", async () => {
  let connects = 0;
  let files = 0;
  const start = {
    connect: async () => {
      connects += 1;
    },
    fileMode: () => {
      files += 1;
    },
  };
  assert.equal(await startTransport(true, start), "file");
  assert.equal(connects, 0);
  assert.equal(files, 1);
  assert.equal(await startTransport(false, start), "whatsapp");
  assert.equal(connects, 1);
  assert.equal(files, 1);
});

test("test instance: a queued message ends in the file and is marked sent", async () => {
  const root = tmp("nucleus-instance-");
  fs.mkdirSync(path.join(root, "memory"));
  const dbPath = path.join(root, "memory", "whatsapp.db");
  new ChatSessionStore(dbPath);
  const store = new OutboundQueueStore(dbPath);
  const file = outboundFilePath(root);
  let ids = 0;
  const drain = new OutboundDrain({
    store,
    resolveTarget: (t) => (t === CHAT ? t : null),
    send: fileSender(file, () => new Date("2026-11-18T12:00:00Z")),
    newMessageId: () => `ID${++ids}`,
    rules: () => buildRules("", "", "/nonexistent-home"),
    withheldNote: "({count} withheld)",
    mediaMaxBytes: 1024,
    log: { info() {}, warn() {}, error() {} },
    fatal: async (m) => {
      throw new Error(m);
    },
  });
  drain.linkUp();
  const id = store.enqueue({ target: CHAT, body: "reminder: test body", source: "reminder" });
  await drain.tick();
  assert.equal(store.status(id), "sent");
  const lines = fs.readFileSync(file, "utf8").trim().split("\n").map((l) => JSON.parse(l) as FileLine);
  assert.equal(lines.length, 1);
  assert.deepEqual(lines[0], {
    time: "2026-11-18T12:00:00.000Z",
    id,
    target: CHAT,
    jid: CHAT,
    kind: "text",
    source: "reminder",
    body: "reminder: test body",
    msgId: "ID1",
  });
  // A second tick sends nothing again.
  await drain.tick();
  assert.equal(fs.readFileSync(file, "utf8").trim().split("\n").length, 1);
});
