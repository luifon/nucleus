// Inbound media (ADR-018, ADR-013) handled again after a crash AFTER its
// hand-off (ADR-033): the archive, its replies and its jobs happened, the
// bot stopped before recording the message as handled, and WhatsApp
// delivers it again. Nothing new is queued, archived or started.

import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import type { WAMessage } from "@whiskeysockets/baileys";
import { ChatSessionStore, OutboundQueueStore } from "./db.js";
import { DocStore, DocumentTransferPending } from "./docstore.js";
import { handleInboundMedia, routeInboundMedia, type MediaDeps, type StoredMedia } from "./inbound_media_flow.js";
import { JobStore } from "./jobs.js";
import { dmChatOff } from "./operator_dm.js";
import { DEFAULT_TEXTS } from "./texts.js";

// A synthetic DM chat id built at runtime (the secrets scanner reads a
// literal JID as a real identifier).
const DM = ["5500000000000", "s.whatsapp.net"].join("@");

function setup() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "nucleus-media-"));
  const dbPath = path.join(dir, "whatsapp.db");
  new ChatSessionStore(dbPath);
  const outbound = new OutboundQueueStore(dbPath);
  const jobsDb = path.join(dir, "jobs.db");
  const jobStore = new JobStore({ dbPath: jobsDb });
  const docStore = new DocStore({ dbPath: path.join(dir, "documents.db"), documentsDir: path.join(dir, "docs") });
  const calls = { act: 0, import: 0, enrich: 0 };
  const d: MediaDeps = {
    mediaMaxBytes: 1024 * 1024,
    docStore,
    jobStore,
    outbound,
    texts: DEFAULT_TEXTS,
    formatReply: (b) => b,
    download: async () => Buffer.from("file bytes"),
    presence: async () => {},
    fireEnrich: (record, chatId, sourceKey) => {
      calls.enrich += 1;
      if (sourceKey && !jobStore.bySourceKey(sourceKey)) {
        jobStore.insert({ kind: "enrich", chatId, docId: record.id, instruction: "enrich", sourceKey });
      }
    },
    startAct: (o) => {
      calls.act += 1;
      const jobId = jobStore.insert({ kind: "act", chatId: o.chatId, docId: o.record.id, instruction: o.instruction, sourceKey: o.sourceKey });
      jobStore.markDone(jobId, "the total is 42");
      return { jobId, promise: Promise.resolve({ jobId, reply: "the total is 42", elapsedMs: 1 }) };
    },
    runImport: async (record, chatId, sourceKey) => {
      calls.import += 1;
      const jobId = jobStore.insert({ kind: "vault-import", chatId, docId: record.id, instruction: "import", sourceKey });
      jobStore.markDone(jobId, "{}");
      docStore.recordImport(record.id, "5-Resources/Imported/x.md", chatId);
      return "imported";
    },
    quickWindow: async (p) => ({ settled: true, value: await p }),
    log: { info() {}, warn() {}, error() {} },
  };
  const rows = () => outbound.pending(100).length;
  const jobs = () => (new DatabaseSync(jobsDb).prepare(`SELECT COUNT(*) AS n FROM jobs`).get() as { n: number }).n;
  return { d, rows, jobs, calls };
}

const doc = (id: string, caption: string) =>
  ({
    key: { id, remoteJid: DM },
    message: { documentMessage: { fileName: "receipt.pdf", mimetype: "application/pdf", fileLength: 10, caption } },
  }) as unknown as WAMessage;

test("an archived document handled again queues no second reply and starts no second enrichment", async () => {
  const t = setup();
  await handleInboundMedia(t.d, doc("M1", ""), DM, "dm");
  const rows = t.rows();
  await handleInboundMedia(t.d, doc("M1", ""), DM, "dm");
  assert.equal(t.rows(), rows);
  assert.equal(t.jobs(), 1, "one enrichment job");
});

test("an act-on-media message handled again starts no second job and queues no second result", async () => {
  const t = setup();
  await handleInboundMedia(t.d, doc("M2", "act: what is the total?"), DM, "dm");
  const rows = t.rows();
  const jobs = t.jobs();
  await handleInboundMedia(t.d, doc("M2", "act: what is the total?"), DM, "dm");
  assert.equal(t.calls.act, 1, "the act job is not started again");
  assert.equal(t.jobs(), jobs);
  assert.equal(t.rows(), rows);
});

test("a vault-import message handled again imports nothing again", async () => {
  const t = setup();
  await handleInboundMedia(t.d, doc("M3", "vault: receipt"), DM, "dm");
  const rows = t.rows();
  await handleInboundMedia(t.d, doc("M3", "vault: receipt"), DM, "dm");
  assert.equal(t.calls.import, 1, "the import job is not started again");
  assert.equal(t.rows(), rows);
});

test("media in a pending transfer leaves the receipt available for replay", async () => {
  const t = setup();
  const add = t.d.docStore.add.bind(t.d.docStore);
  t.d.docStore.add = () => {
    throw new DocumentTransferPending("transfer pending");
  };
  await assert.rejects(handleInboundMedia(t.d, doc("M10", ""), DM, "dm"), DocumentTransferPending);
  assert.equal(t.rows(), 0);
  assert.equal(t.jobs(), 0);

  t.d.docStore.add = add;
  await handleInboundMedia(t.d, doc("M10", ""), DM, "dm");
  assert.equal(t.rows(), 1);
  assert.equal(t.jobs(), 1);
});

test("a download failure handled again queues one note", async () => {
  const t = setup();
  t.d.download = async () => {
    throw new Error("media expired");
  };
  await handleInboundMedia(t.d, doc("M4", ""), DM, "dm");
  await handleInboundMedia(t.d, doc("M4", ""), DM, "dm");
  assert.equal(t.rows(), 1);
});

test("a document archived before a crash that skipped its enrichment is enriched on replay", async () => {
  const t = setup();
  const realEnrich = t.d.fireEnrich;
  t.d.fireEnrich = () => {}; // the process stopped after the archive commit
  await handleInboundMedia(t.d, doc("M9", ""), DM, "dm");
  assert.equal(t.jobs(), 0, "no enrichment before the crash");
  t.d.fireEnrich = realEnrich;
  await handleInboundMedia(t.d, doc("M9", ""), DM, "dm");
  assert.equal(t.jobs(), 1, "the replay starts the missing enrichment");
  await handleInboundMedia(t.d, doc("M9", ""), DM, "dm");
  assert.equal(t.jobs(), 1, "a further replay adds nothing");
});

// ── ADR-056: the DM chat session is off ──

/** Route `msg` with the real marker file present or absent. */
async function route(t: ReturnType<typeof setup>, msg: WAMessage, o: { off: boolean; operator?: boolean; role?: "dm" | "whatsapp-group" }) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "nucleus-marker-"));
  fs.mkdirSync(path.join(root, "memory"));
  if (o.off) fs.writeFileSync(path.join(root, "memory", "whatsapp-dm-chat.off"), "");
  const recorded: StoredMedia[] = [];
  await routeInboundMedia(t.d, msg, DM, o.role ?? "dm", {
    replyContext: "",
    dmChatOff: () => dmChatOff(root),
    isOperator: async () => o.operator ?? true,
    record: (m) => void recorded.push(m),
  });
  return recorded;
}

const library = (t: ReturnType<typeof setup>) => (t.d.docStore as DocStore).list();

test("chat off: the operator's document is stored and recorded, with no answer and no job", async () => {
  for (const caption of ["act: what is the total?", "vault: receipt", "receipt may"]) {
    const t = setup();
    const [m, ...rest] = await route(t, doc("F1", caption), { off: true });
    assert.equal(rest.length, 0);
    assert.equal(m.kind, "document");
    assert.equal(m.caption, caption);
    assert.equal(m.file.name, "receipt.pdf");
    assert.equal(m.file.type, "application/pdf");
    assert.equal(m.file.error, null);
    const record = t.d.docStore.get(m.file.docId!)!;
    assert.equal(fs.readFileSync(t.d.docStore.pathFor(record), "utf8"), "file bytes");
    assert.equal(t.rows(), 0, "nothing queued for WhatsApp");
    assert.deepEqual(t.calls, { act: 0, import: 0, enrich: 1 });
  }
});

test("chat off: a file is stored with the same record as with the chat on", async () => {
  const stored = async (off: boolean) => {
    const t = setup();
    await route(t, doc("F2", "name: March receipt"), { off });
    const { id: _id, addedAt: _at, ...same } = library(t)[0];
    return same;
  };
  assert.deepEqual(await stored(true), await stored(false));
});

test("chat off: an image, and a document with a caption wrapper", async () => {
  const t = setup();
  const image = { key: { id: "F3" }, message: { imageMessage: { mimetype: "image/png", caption: "the wall" } } } as unknown as WAMessage;
  const [img] = await route(t, image, { off: true });
  assert.equal(img.kind, "image");
  assert.equal(img.caption, "the wall");
  assert.equal(img.file.type, "image/png");
  const wrapped = { key: { id: "F4" }, message: { documentWithCaptionMessage: { message: doc("x", "a note").message } } } as unknown as WAMessage;
  const [w] = await route(t, wrapped, { off: true });
  assert.equal(w.kind, "document");
  assert.equal(w.caption, "a note");
});

test("chat off: a file that cannot be stored is recorded with the reason, with no answer", async () => {
  const t = setup();
  t.d.download = async () => {
    throw new Error("media expired");
  };
  const [m] = await route(t, doc("F5", "invoice"), { off: true });
  assert.equal(m.file.docId, null);
  assert.match(m.file.error!, /media expired/);
  t.d.mediaMaxBytes = 1;
  const [big] = await route(t, doc("F6", ""), { off: true });
  assert.ok(big.file.error);
  assert.equal(t.rows(), 0);
});

test("chat off: another contact's file is left alone, and a group file is handled as before", async () => {
  const t = setup();
  assert.deepEqual(await route(t, doc("F7", ""), { off: true, operator: false }), []);
  assert.equal(library(t).length, 0);
  assert.deepEqual(await route(t, doc("F8", ""), { off: true, role: "whatsapp-group" }), []);
  assert.equal(t.rows(), 1);
});

test("chat on: the file is answered and its act job runs, and nothing is recorded", async () => {
  const t = setup();
  assert.deepEqual(await route(t, doc("F9", "act: what is the total?"), { off: false }), []);
  assert.equal(t.calls.act, 1);
  assert.equal(t.rows(), 2, "the archive line and the result");
});
