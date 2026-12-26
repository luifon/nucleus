// ADR-056: the operator's DM messages handed to the external receiver.

import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import { receiverTimeoutMs } from "./config.js";
import { DocStore } from "./docstore.js";
import {
  ExternalReceiver,
  HOLD_MAX_MS,
  RETRY_FIRST_MS,
  RETRY_MAX_MS,
  parseReceiverCommand,
  receiverMessage,
  retryDelayMs,
  runReceiver,
  type ReceiverMessage,
  type RunResult,
} from "./external_receiver.js";
import { isForwarded, unwrapped } from "./message_content.js";
import { WorkStore, dmChatOff, nextBatchMs } from "./operator_dm.js";
import { buildRules } from "./secret_filter.js";

const DM = ["5500000000000", "s.whatsapp.net"].join("@");
const T0 = Date.parse("2026-01-02T03:04:05.000Z");
const NODE = process.execPath;

function tmp(): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), "nucleus-receiver-"));
}

function setup() {
  const dir = tmp();
  const dbPath = path.join(dir, "whatsapp.db");
  const t = {
    dir,
    dbPath,
    store: new WorkStore(dbPath),
    docs: new DocStore({ dbPath: path.join(dir, "documents.db"), documentsDir: path.join(dir, "docs") }),
    add: (id: string, atMs = T0, over: Partial<Parameters<WorkStore["recordInbound"]>[0]> = {}) =>
      t.store.recordInbound({
        chatId: DM,
        waMsgId: id,
        text: `text ${id}`,
        inputKind: "text",
        contentKind: "text",
        forwarded: false,
        deliver: true,
        arrival: { atMs, waTs: null },
        ...over,
      }),
    rows: () => {
      const db = new DatabaseSync(dbPath, { readOnly: true });
      const all = db
        .prepare("SELECT inbound_id, status, attempts, next_attempt_at, last_error FROM external_delivery ORDER BY inbound_id")
        .all()
        .map((r) => ({ ...r }) as Record<string, any>);
      db.close();
      return all;
    },
  };
  return t;
}

/** Receivers whose runs are answered by `reply`, with a settable clock. */
function fake(t: ReturnType<typeof setup>, reply: (m: ReceiverMessage) => string | null | Promise<string | null>) {
  const seen: string[] = [];
  const logs: unknown[] = [];
  const clock = { now: T0 + 1000 };
  const push = (o: object, m: string) => void logs.push({ o, m });
  const make = (store: any = t.store) =>
    new ExternalReceiver({
      setting: { argv: ["/fake"] },
      timeoutMs: 1000,
      cwd: t.dir,
      store,
      docs: t.docs,
      rules: () => buildRules("SOME_TOKEN=tok-value-123456\n", "", ""),
      log: { info: push, warn: push, error: push },
      now: () => clock.now,
      run: async (_argv, input): Promise<RunResult> => {
        const m = JSON.parse(input) as ReceiverMessage;
        seen.push(m.message_id);
        return { error: await reply(m), stdout: "saw tok-value-123456", stderr: "" };
      },
    });
  return { seen, logs, clock, make };
}

test("the setting is split without a shell and needs an absolute path", () => {
  assert.equal(parseReceiverCommand(undefined), null);
  assert.equal(parseReceiverCommand("  "), null);
  assert.deepEqual(parseReceiverCommand("/opt/recv --bot 'main bot' \"\" $HOME"), {
    argv: ["/opt/recv", "--bot", "main bot", "", "$HOME"],
  });
  assert.deepEqual(parseReceiverCommand("'/opt/My App/recv' --x"), { argv: ["/opt/My App/recv", "--x"] });
  assert.ok("error" in parseReceiverCommand("recv --x")!);
  assert.ok("error" in parseReceiverCommand("/opt/recv 'open")!);
});

test("timeout setting and retry waits", () => {
  assert.equal(receiverTimeoutMs({}), 60_000);
  assert.equal(receiverTimeoutMs({ timeout_secs: 5 }), 5_000);
  assert.equal(receiverTimeoutMs({ timeout_secs: -1 }), 60_000);
  assert.deepEqual([1, 2, 3].map(retryDelayMs), [RETRY_FIRST_MS, RETRY_FIRST_MS * 2, RETRY_FIRST_MS * 4]);
  assert.equal(retryDelayMs(500), RETRY_MAX_MS);
});

test("the JSON of a text reply and of a stored file", () => {
  const t = setup();
  t.add("A", T0, { quoted: { msgId: "Q", author: "bot", text: "the question" } });
  assert.deepEqual(receiverMessage(t.store.nextDelivery()!, t.docs), {
    version: 1,
    id: 1,
    message_id: "A",
    received_at: "2026-01-02T03:04:05.000Z",
    kind: "text",
    forwarded: false,
    text: "text A",
    file: null,
    quoted: { message_id: "Q", author: "bot", text: "the question" },
  });
  t.store.markDelivered(1);

  const { record } = t.docs.add({
    data: Buffer.from("bytes"),
    logicalName: "receipt",
    filename: "r.pdf",
    mimetype: "application/pdf",
    source: "inbound-dm",
    channel: DM,
  });
  t.add("B", T0, {
    text: "",
    inputKind: "document",
    contentKind: "document",
    forwarded: true,
    file: { docId: record.id, name: "r.pdf", type: "application/pdf", error: null },
  });
  const m = receiverMessage(t.store.nextDelivery()!, t.docs);
  assert.equal(m.kind, "document");
  assert.equal(m.forwarded, true);
  assert.equal(m.quoted, null);
  assert.deepEqual(m.file, {
    document_id: record.id,
    path: t.docs.pathFor(record),
    name: "r.pdf",
    library_name: "receipt",
    type: "application/pdf",
    bytes: 5,
    error: null,
  });
  assert.equal(fs.readFileSync(m.file!.path!, "utf8"), "bytes");
  fs.renameSync(m.file!.path!, path.join(t.dir, "moved"));
  assert.equal(receiverMessage(t.store.nextDelivery()!, t.docs).file!.path, null, "a missing file has no path");
});

test("a message is queued only with `deliver`, and once", () => {
  const t = setup();
  assert.equal(t.add("A", T0, { deliver: false }), true);
  assert.equal(t.store.nextDelivery(), null);
  assert.equal(t.add("B"), true);
  assert.equal(t.add("B"), false);
  assert.equal(t.rows().length, 1);
  assert.deepEqual(t.store.textsByWaMsgId("B").map((r) => ({ ...r })), [{ chatId: DM, text: "text B", inputKind: "text" }]);
});

test("a table from before the feature is extended and its rows are not delivered", () => {
  const dbPath = path.join(tmp(), "whatsapp.db");
  const old = new DatabaseSync(dbPath);
  old.exec(`CREATE TABLE work_inbound (id INTEGER PRIMARY KEY AUTOINCREMENT, item_key TEXT NOT NULL, chat_id TEXT NOT NULL,
    wa_msg_id TEXT NOT NULL, text TEXT NOT NULL, received_at TEXT NOT NULL, input_kind TEXT NOT NULL DEFAULT 'unknown');
    INSERT INTO work_inbound (item_key, chat_id, wa_msg_id, text, received_at, input_kind)
    VALUES ('chat', 'c', 'M', 'old', '2025-01-01T00:00:00.000Z', 'voice')`);
  old.close();
  new WorkStore(dbPath).close();
  const store = new WorkStore(dbPath);
  assert.equal(store.nextDelivery(), null);
  assert.equal(store.textsByWaMsgId("M")[0].inputKind, "voice");
});

test("a failed message is retried with a growing wait, blocks later ones, and survives a restart", async () => {
  const t = setup();
  t.add("A");
  t.add("B", T0 + 1);
  let failures = 2;
  const f = fake(t, (m) => (m.message_id === "A" && failures-- > 0 ? "exit code 1" : null));
  let r = f.make();
  await r.tick();
  await r.tick();
  assert.deepEqual(f.seen, ["A"], "not before the wait is over, and B waits");
  assert.deepEqual(t.rows()[0], {
    inbound_id: 1,
    status: "pending",
    attempts: 1,
    next_attempt_at: f.clock.now + RETRY_FIRST_MS,
    last_error: "exit code 1",
  });
  // Restart: a new store and a new receiver on the same database.
  t.store.close();
  t.store = new WorkStore(t.dbPath);
  r = f.make();
  await r.tick();
  assert.deepEqual(f.seen, ["A"]);
  f.clock.now += RETRY_FIRST_MS;
  await r.tick();
  assert.deepEqual(f.seen, ["A", "A"]);
  assert.equal(t.rows()[0].next_attempt_at, f.clock.now + RETRY_FIRST_MS * 2);
  f.clock.now += RETRY_FIRST_MS * 2;
  await r.tick();
  await r.tick();
  assert.deepEqual(f.seen, ["A", "A", "A", "B"]);
  assert.ok(t.rows().every((x) => x.status === "delivered"));
  assert.ok(!JSON.stringify(f.logs).includes("tok-value-123456"), "logged output is filtered");
  assert.ok(JSON.stringify(f.logs).includes("[redacted]"));
});

test("messages go in arrival order, also when an earlier one is recorded later", async () => {
  const t = setup();
  const f = fake(t, () => null);
  const r = f.make();
  const release = r.hold(T0); // a voice memo being transcribed
  t.add("later", T0 + 500);
  await r.tick();
  assert.deepEqual(f.seen, []);
  t.add("voice", T0);
  await r.tick();
  assert.deepEqual(f.seen, ["voice"], "the hold does not block its own message");
  release();
  await r.tick();
  assert.deepEqual(f.seen, ["voice", "later"]);

  r.hold(T0 + 600);
  t.add("next", T0 + 700);
  await r.tick();
  assert.equal(f.seen.length, 2);
  f.clock.now = T0 + 600 + HOLD_MAX_MS;
  await r.tick();
  assert.deepEqual(f.seen, ["voice", "later", "next"], "a hold ends after its limit");
});

test("a success whose row could not be written is not run again", async () => {
  const t = setup();
  t.add("A");
  const f = fake(t, () => null);
  let broken = true;
  const r = f.make({
    nextDelivery: () => t.store.nextDelivery(),
    markDeliveryFailed: () => assert.fail("not a failure"),
    markDelivered: (id: number, at: number) => {
      if (broken) throw new Error("database is locked");
      t.store.markDelivered(id, at);
    },
  });
  await assert.rejects(r.tick());
  await assert.rejects(r.tick());
  broken = false;
  await r.tick();
  assert.deepEqual(f.seen, ["A"]);
  assert.equal(t.rows()[0].status, "delivered");
});

test("a success is not run again when its output cannot be filtered", async () => {
  const t = setup();
  t.add("A");
  let runs = 0;
  const r = new ExternalReceiver({
    setting: { argv: ["/fake"] },
    timeoutMs: 1000,
    cwd: t.dir,
    store: t.store,
    docs: t.docs,
    rules: () => {
      throw new Error("rules not readable");
    },
    log: { info() {}, warn() {}, error() {} },
    run: async () => {
      runs += 1;
      return { error: null, stdout: "x", stderr: "" };
    },
  });
  await assert.rejects(r.tick());
  await r.tick();
  assert.equal(runs, 1);
  assert.equal(t.rows()[0].status, "delivered");
});

test("two batches in the same millisecond keep their order", () => {
  const now = Date.now() + 60_000;
  const [a, b, c] = [nextBatchMs(now), nextBatchMs(now), nextBatchMs(now - 5)];
  assert.ok(a < b && b < c);
});

test("a wrapped file is always unwrapped, wrapped text only for the receiver", () => {
  const wrap = (message: object) => ({ key: { id: "W" }, message: { ephemeralMessage: { message } } }) as any;
  assert.ok(unwrapped(wrap({ imageMessage: {} }), false).message!.imageMessage);
  const text = wrap({ conversation: "hi" });
  assert.equal(unwrapped(text, false), text);
  assert.equal(unwrapped(text, true).message!.conversation, "hi");
  const plain = { key: { id: "P" }, message: { conversation: "hi" } } as any;
  assert.equal(unwrapped(plain, true), plain);
});

test("ticks do not overlap, and nothing starts after a stop", async () => {
  const t = setup();
  t.add("A");
  t.add("B", T0 + 1);
  let finish!: (v: null) => void;
  const f = fake(t, () => new Promise((res) => (finish = res)));
  const r = f.make();
  const first = r.tick();
  await new Promise((res) => setImmediate(res));
  await r.tick();
  assert.deepEqual(f.seen, ["A"]);
  const stopped = r.stop(1000);
  finish(null);
  await Promise.all([first, stopped]);
  await r.tick();
  assert.deepEqual(f.seen, ["A"]);
  assert.deepEqual(t.rows().map((x) => x.status), ["delivered", "pending"]);
});

test("an unusable setting keeps the messages", async () => {
  const t = setup();
  t.add("A");
  const r = new ExternalReceiver({
    setting: { error: "bad" },
    timeoutMs: 1,
    cwd: t.dir,
    store: t.store,
    docs: t.docs,
    rules: () => buildRules("", "", ""),
    log: { info() {}, warn() {}, error() {} },
    run: () => assert.fail("must not run"),
  });
  await r.tick();
  assert.equal(t.rows()[0].status, "pending");
});

test("a real command: input, exit code, output, environment", async () => {
  process.env.NUCLEUS_TEST_ONLY_VALUE = "not for the receiver";
  const js = `let s="";process.stdin.on("data",d=>s+=d).on("end",()=>{console.log(s+"|"+(process.env.NUCLEUS_TEST_ONLY_VALUE??"unset")+"|"+process.argv[1]);console.error("e");process.exitCode=Number(process.argv[2])})`;
  const o = { cwd: tmp(), timeoutMs: 20_000 };
  const run = (code: string) => runReceiver([NODE, "-e", js, "$HOME x", code], "héllo", o);
  const [ok, bad, early, missing] = await Promise.all([
    run("0"),
    run("3"),
    // Exits without reading a large input: the exit code decides.
    runReceiver(["/usr/bin/true"], "x".repeat(1_000_000), o),
    runReceiver(["/nonexistent/receiver"], "x", o),
  ]);
  delete process.env.NUCLEUS_TEST_ONLY_VALUE;
  assert.deepEqual(ok, { error: null, stdout: "héllo|unset|$HOME x\n", stderr: "e\n" });
  assert.equal(bad.error, "exit code 3");
  assert.equal(early.error, null);
  assert.match(missing.error!, /could not start.*ENOENT/);
});

test("a run past its time limit fails and its child processes end", async () => {
  const dir = tmp();
  const pidFile = path.join(dir, "pid");
  // The command starts a child and exits 0 on SIGTERM; still a failure.
  const res = await runReceiver(["/bin/sh", "-c", `sleep 60 & echo $! > "${pidFile}"; trap 'exit 0' TERM; wait`], "", {
    cwd: dir,
    timeoutMs: 700,
  });
  assert.equal(res.error, "timed out after 700 ms");
  const pid = Number(fs.readFileSync(pidFile, "utf8"));
  assert.throws(() => process.kill(pid, 0), "the child process has ended");
});

test("the marker file is read each time; forwarded files are recognised", () => {
  const root = tmp();
  fs.mkdirSync(path.join(root, "memory"));
  assert.equal(dmChatOff(root), false);
  fs.writeFileSync(path.join(root, "memory", "whatsapp-dm-chat.off"), "");
  assert.equal(dmChatOff(root), true);
  const doc = { documentMessage: { contextInfo: { isForwarded: true } } };
  assert.equal(isForwarded({ documentWithCaptionMessage: { message: doc } }), true);
  assert.equal(isForwarded({ imageMessage: {} }), false);
});
