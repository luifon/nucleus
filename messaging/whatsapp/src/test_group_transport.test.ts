// S14's one explicit real-service exception, exercised without a connection.
import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { instanceWhatsApp, readInstanceWhatsApp, whatsappAuthDir, TEST_GROUP_ENV } from "./instance.js";
import { GroupAllowlist, redirectTestTarget, prepareTestGroupSend, sendToAllowedTarget,
  resolveQueuedTarget, resolveTarget, enqueueRefusal, testGroupSocketOptions, acceptsInboundTarget, acceptsRetryTarget, isTestGroupSelfMessage, type TargetConfig } from "./target_policy.js";
import type { WAMessage } from "@whiskeysockets/baileys";
import { withInboundMessage, sendPresenceToTarget, reuploadFromTarget, retryMessage } from "./test_group_transport.js";
import { botTransport } from "./file_transport.js";
import { ChatSessionStore, OutboundQueueStore } from "./db.js";
import { OutboundDrain, OUTBOUND_MAX_ATTEMPTS } from "./outbound_drain.js";
import { buildRules } from "./secret_filter.js";

const GROUP = ["12345", "g.us"].join("@");
const FOREIGN = ["23456", "g.us"].join("@");
const PERSONAL_JID_SUFFIX = "@s.whatsapp.net";
const OP = ["1234", "5678"].join("");
const OTHER = ["1234", "5679"].join("");
const LID = ["8765", "4321"].join("");
const cfg: TargetConfig = {
  testInstance: true,
  testWhatsApp: instanceWhatsApp(true, "group", true, GROUP, "test.acceptance-a"),
  operatorId: OP, operatorLids: new Set([LID]), allowedDmSenders: new Set([OP, OTHER]),
  allowedChatIds: [FOREIGN], brainDumpChatIds: [FOREIGN],
  allowedGroupNames: ["Other group"], brainDumpGroupNames: ["Capture group"],
};
const allowed = ["dm", OP, `${OP}${PERSONAL_JID_SUFFIX}`, `${LID}@lid`, GROUP];
const denied = [OTHER, `${OTHER}@s.whatsapp.net`, FOREIGN, "Other group", "Capture group", "nobody", "status@broadcast"];
const groups = new GroupAllowlist(cfg, [{ jid: FOREIGN, subject: "Other group" }]);
const rules = () => buildRules("", "", "/no-home");
const tmp = () => fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "nucleus-group-")));

const cases = JSON.parse(fs.readFileSync(path.join(import.meta.dirname, "../../../core/fixtures/instance-whatsapp-cases.json"), "utf8")).cases;
test("the Rust and TypeScript group-mode fixtures make the same closed decision", { timeout: 5000 }, () => {
  for (const c of cases) {
    const group = c.group_parts?.join("@") ?? null;
    const read = () => instanceWhatsApp(c.test, c.mode, c.confirmed, group, c.prefix ?? null);
    if (c.expected === "refused") assert.throws(read, Error, c.name);
    else assert.equal(read().mode, c.expected, c.name);
  }
});

test("each target-policy path permits only the operator DM and exactly one group", { timeout: 5000 }, async () => {
  assert.deepEqual([...groups.roles.keys()], [GROUP]);
  assert.equal(groups.byName.size, 0);
  for (const target of [...allowed, ...denied]) {
    const want = allowed.includes(target) ? GROUP : null;
    assert.equal(redirectTestTarget(target, cfg), want, target);
    assert.equal(resolveTarget(target, cfg, groups), want, target);
    assert.equal(await resolveQueuedTarget({ target, source: "work:1", config: cfg, groups,
      operatorDm: () => `${OP}${PERSONAL_JID_SUFFIX}`, operatorPhone: OP, isOperator: async () => false }), want, target);
    assert.equal(enqueueRefusal(target, cfg) === null, want !== null, target);
  }
  assert.equal(redirectTestTarget(OP, { ...cfg, testInstance: false }), null);
  assert.equal(acceptsInboundTarget({ ...cfg, testInstance: false }, GROUP), false);
});

test("send.ts's real policy boundary uses a fake send and prefixes text and supported media", { timeout: 5000 }, async () => {
  const sent: { jid: string; content: object }[] = [];
  const send = async (jid: string, content: object) => { sent.push({ jid, content }); };
  for (const target of allowed) await sendToAllowedTarget(target, { text: "hello" }, cfg, groups, send);
  for (const target of denied) await assert.rejects(sendToAllowedTarget(target, { text: "never" }, cfg, groups, send));
  assert.equal(sent.length, allowed.length);
  assert.ok(sent.every((m) => m.jid === GROUP && (m.content as any).text === "[Nucleus test test.acceptance-a] hello"));
  for (const content of [{ image: Buffer.from("x") }, { document: Buffer.from("x"), caption: "caption" }]) {
    const result = prepareTestGroupSend("dm", content, cfg);
    assert.equal(result.jid, GROUP);
    assert.match((result.content as any).caption, /^\[Nucleus test test\.acceptance-a\] /);
  }
});

test("the group transport connects only the fake connection and sends only to the group", { timeout: 5000 }, async () => {
  const root = tmp();
  let connects = 0;
  const sent: string[] = [];
  const transport = botTransport({ ...cfg, testInstance: true, workspaceRoot: root }, {
    connect: async () => { connects++; }, send: async (jid, content) => {
      sent.push(jid); assert.match((content as any).text, /^\[Nucleus test /); return undefined;
    },
  });
  assert.equal(transport.mode, "group");
  await transport.start(() => assert.fail("group mode is not file mode"));
  assert.equal(connects, 1);
  await transport.send(OP, { text: "hello" }, { messageId: "fake-1" }, {} as any);
  await assert.rejects(async () => transport.send(FOREIGN, { text: "never" }, { messageId: "fake-2" }, {} as any));
  assert.deepEqual(sent, [GROUP]);
  assert.ok(!fs.existsSync(transport.outboundFile));
  assert.throws(() => botTransport({ ...cfg, testInstance: false, workspaceRoot: root }, { connect: async () => {}, send: async () => undefined }));
});

test("drain, ack and enqueue-media targets meet at the same fake group send", { timeout: 10000 }, async () => {
  const root = tmp(); const db = path.join(root, "memory/whatsapp.db");
  fs.mkdirSync(path.dirname(db), { recursive: true }); new ChatSessionStore(db);
  const store = new OutboundQueueStore(db); const sent: string[] = [];
  const transport = botTransport({ ...cfg, testInstance: true, workspaceRoot: root }, { connect: async () => {},
    send: async (jid, content) => {
      sent.push(jid);
      const payload = content as any;
      assert.match(payload.text ?? payload.caption, /^\[Nucleus test /);
      return undefined;
    } });
  let ids = 0;
  const drain = new OutboundDrain({ store,
    resolveTarget: (target, source) => resolveQueuedTarget({ target, source, config: cfg, groups,
      operatorDm: () => null, operatorPhone: OP, isOperator: async () => false }),
    send: transport.send, newMessageId: () => `fake-${++ids}`,
    gate: async (maxMs) => ({ granted: true, maxMs, deadlineMs: null, release() {} }),
    rules, withheldNote: "withheld", mediaMaxBytes: 1024,
    log: { info() {}, warn() {}, error() {} }, fatal: async () => assert.fail("no connection") });
  const queued: number[] = [];
  for (const source of ["braindump-ack", "enqueue-media", "reminders"]) {
    for (const target of [...allowed, ...denied]) {
      if (enqueueRefusal(target, cfg) === null) queued.push(store.enqueue({ target, body: "hello", source }));
      else assert.ok(denied.includes(target));
    }
  }
  for (const kind of ["image", "document"] as const) {
    const mediaPath = path.join(root, `staged-${kind}.bin`);
    fs.writeFileSync(mediaPath, "fake media");
    queued.push(store.enqueue({ target: OP, body: "media caption", source: "enqueue-media", kind, mediaPath,
      mimetype: kind === "image" ? "image/png" : "application/octet-stream", filename: "fixture.bin" }));
  }
  const foreignRow = store.enqueue({ target: FOREIGN, body: "must be refused at drain", source: "copied-row" });
  drain.linkUp();
  for (let attempt = 0; attempt < OUTBOUND_MAX_ATTEMPTS; attempt++) await drain.tick();
  assert.ok(queued.every((id) => store.status(id) === "sent"));
  assert.equal(store.status(foreignRow), "failed");
  assert.equal(sent.length, queued.length); assert.ok(sent.every((jid) => jid === GROUP));
});

test("foreign inbound and test-device output are dropped before any fake storage", { timeout: 5000 }, () => {
  const stored: string[] = [];
  const options = testGroupSocketOptions(cfg);
  assert.deepEqual(testGroupSocketOptions({ testInstance: false }), {});
  assert.equal(options.shouldIgnoreJid?.(FOREIGN), true);
  assert.equal(options.shouldIgnoreJid?.(GROUP), false);
  for (const jid of [FOREIGN, `${OP}${PERSONAL_JID_SUFFIX}`, GROUP]) {
    if (options.shouldIgnoreJid?.(jid)) continue;
    if (acceptsInboundTarget(cfg, jid, "operator text")) stored.push(jid);
  }
  assert.deepEqual(stored, [GROUP]);
  assert.equal(isTestGroupSelfMessage(cfg, GROUP, true, "operator text"), true);
  assert.equal(isTestGroupSelfMessage(cfg, FOREIGN, true, "operator text"), false);
  assert.equal(isTestGroupSelfMessage(cfg, GROUP, true, "[Nucleus test test.acceptance-b] reply"), false);
  assert.equal(acceptsInboundTarget(cfg, GROUP, "[Nucleus test test.acceptance-b] reply"), false);
  assert.equal(acceptsRetryTarget(cfg, FOREIGN, FOREIGN, "[Nucleus test test.acceptance-a] reply"), false);
  assert.equal(acceptsRetryTarget(cfg, GROUP, FOREIGN, "[Nucleus test test.acceptance-a] reply"), false);
  assert.equal(acceptsRetryTarget(cfg, GROUP, GROUP, "copied live output"), false);
  assert.equal(acceptsRetryTarget(cfg, GROUP, GROUP, "[Nucleus test test.acceptance-a] reply"), true);
  const source = fs.readFileSync(path.join(import.meta.dirname, "index.ts"), "utf8");
  assert.ok(source.includes("...testGroupSocketOptions(config)"));
  assert.ok(fs.readFileSync(path.join(import.meta.dirname, "send.ts"), "utf8").includes("...testGroupSocketOptions(config)"));
  const handler = source.slice(source.indexOf("async function handleMessage("));
  assert.match(handler, /^async function handleMessage[^}]+withInboundMessage\(bot\.config, msg, \(chatId\) => handleAcceptedMessage/);
  assert.match(source, /sendPresenceToTarget\(testGroupConfig, chatId,/);
  assert.match(source, /reuploadFromTarget\(testGroupConfig, msg,/);
  assert.match(source, /getMessage: \(key\) => retryMessage\(config, key,/);
  assert.match(source, /const accepted = messages\.filter/);
  const cleanup = source.slice(source.indexOf("async function runLegacyGroupCleanup("));
  assert.ok(cleanup.indexOf('testWhatsApp.mode === "group"') < cleanup.indexOf("cleanupLegacyGroups("));
});

test("auth and target settings belong to this instance and refuse linked folders", { timeout: 5000 }, () => {
  const root = tmp(); const outside = tmp();
  fs.writeFileSync(path.join(root, "nucleus.toml"), '[instance]\ntest = true\nwhatsapp_transport = "group"\nallow_real_whatsapp_to_test_group = true\n');
  fs.writeFileSync(path.join(root, ".env"), `NUCLEUS_LAUNCHD_PREFIX=test.acceptance-a\n${TEST_GROUP_ENV}=${GROUP}\n`);
  const mode = readInstanceWhatsApp(root, {});
  assert.equal(mode.mode, "group");
  const auth = whatsappAuthDir(root, mode);
  assert.equal(auth, path.join(root, ".nucleus/whatsapp-group-auth"));
  assert.equal(fs.statSync(auth).mode & 0o777, 0o700);
  const credential = path.join(outside, "creds.json"); fs.writeFileSync(credential, "{}");
  fs.symlinkSync(credential, path.join(auth, "creds.json"));
  assert.throws(() => whatsappAuthDir(root, mode));
  fs.unlinkSync(path.join(auth, "creds.json"));
  fs.linkSync(credential, path.join(auth, "creds.json"));
  assert.throws(() => whatsappAuthDir(root, mode));
  fs.unlinkSync(path.join(auth, "creds.json"));
  const linked = tmp(); fs.symlinkSync(outside, path.join(linked, ".nucleus"));
  assert.throws(() => whatsappAuthDir(linked, mode));
  assert.deepEqual(fs.readdirSync(outside), ["creds.json"], "nothing was created through the link");
  fs.writeFileSync(path.join(root, "nucleus.toml"), '[instance]\ntest = false\n');
  assert.throws(() => readInstanceWhatsApp(root, {}));
});

test("the dispatcher admits only input from the test group and skips labelled wrapped echoes", async () => {
  const calls: string[] = [];
  const receive = async (jid: string) => { calls.push(jid); };
  const label = "[Nucleus test another-instance] reply";
  const m = (jid: string, message: WAMessage["message"]): WAMessage =>
    ({ key: { remoteJid: jid, fromMe: true }, message });
  await withInboundMessage(cfg, m(FOREIGN, { conversation: "foreign" }), receive);
  await withInboundMessage(cfg, m(GROUP, { conversation: label }), receive);
  await withInboundMessage(cfg, m(GROUP, { ephemeralMessage: { message: { conversation: label } } }), receive);
  await withInboundMessage(cfg, m(GROUP, { viewOnceMessage: { message: { imageMessage: { caption: label } } } }), receive);
  await withInboundMessage(cfg, m(GROUP, { protocolMessage: { editedMessage: { extendedTextMessage: { text: label } } } }), receive);
  await withInboundMessage(cfg, m(GROUP, { conversation: "operator input" }), receive);
  assert.deepEqual(calls, [GROUP]);
});

test("presence redirects the operator and refuses every foreign destination", async () => {
  const calls: string[] = [];
  const send = async (jid: string) => { calls.push(jid); };
  await sendPresenceToTarget(cfg, `${OP}${PERSONAL_JID_SUFFIX}`, send);
  await sendPresenceToTarget(cfg, FOREIGN, send);
  await sendPresenceToTarget(cfg, OTHER, send);
  assert.deepEqual(calls, [GROUP]);
});

test("the current socket only reuploads admitted media", async () => {
  const original = { key: { remoteJid: GROUP }, message: { imageMessage: { caption: "operator" } } };
  let calls = 0;
  const reupload = async () => { calls++; return original; };
  await assert.rejects(reuploadFromTarget(cfg, { ...original, key: { remoteJid: FOREIGN } }, reupload));
  assert.equal(await reuploadFromTarget(cfg, original, reupload), original);
  assert.equal(calls, 1);
});

test("retry only returns its own visibly tagged message from the selected group", async () => {
  const labelled = { conversation: "[Nucleus test this-instance] reply" };
  const plain = { conversation: "live reply" };
  assert.equal(await retryMessage(cfg, { remoteJid: FOREIGN }, () => ({ jid: FOREIGN, message: labelled })), undefined);
  assert.equal(await retryMessage(cfg, { remoteJid: GROUP }, () => ({ jid: FOREIGN, message: labelled })), undefined);
  assert.equal(await retryMessage(cfg, { remoteJid: GROUP }, () => ({ jid: GROUP, message: plain })), undefined);
  assert.equal(await retryMessage(cfg, { remoteJid: GROUP }, () => ({ jid: GROUP, message: labelled })), labelled);
});
