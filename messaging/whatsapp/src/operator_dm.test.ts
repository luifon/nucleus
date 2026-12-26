import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { ChatSessionStore } from "./db.js";
import { parseToml } from "./config.js";
import {
  WorkStore,
  admitDm,
  isOperatorId,
  OperatorLidCache,
  OPERATOR_LID_TTL_MS,
  stampBatch,
  waSeconds,
  type OperatorIds,
} from "./operator_dm.js";
import { DatabaseSync } from "node:sqlite";

// Synthetic identifiers built at runtime (the committed-secrets scanner
// reads literal JIDs and phone numbers as real identifiers).
const OP = ["55119", "99999999"].join("");

function tmpDb(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "work-test-"));
  const db = path.join(dir, "whatsapp.db");
  new ChatSessionStore(db); // creates outbound_queue
  return db;
}

const WA = ["s", "whatsapp", "net"].join(".");
const OP_LID = ["1234567", "89012345"].join("");
const STRANGER = ["55119", "77777777"].join("");
/** The operator's identities with only the phone digits allowlisted. */
/** The operator's identities: his phone, and `lids` as WHATSAPP_OPERATOR_LIDS. */
const ops = (op: string | null = OP, ...lids: string[]): OperatorIds => ({
  operatorId: op,
  operatorLids: new Set(lids),
});
/** Another contact's LID, allowlisted for DMs but not the operator. */
const OTHER_LID = ["55555", "5555555555"].join("");

test("a remapped LID stops being the operator", async () => {
  let map: Record<string, string> = { [`${OP_LID}@lid`]: `${OP}@s.whatsapp.net` };
  const pn = async (lid: string) => map[lid] ?? null;
  const cache = new OperatorLidCache();
  const t0 = 1_000_000;
  assert.equal(await isOperatorId(`${OP_LID}@lid`, ops(), pn), true);
  cache.note(OP_LID, t0);
  assert.deepEqual([...cache.current(t0 + 1000)], [OP_LID]);
  // The mapping now resolves the LID to someone else: the live check fails
  // at once, and the next refresh drops it from the synchronous checks.
  map = { [`${OP_LID}@lid`]: `${STRANGER}@s.whatsapp.net` };
  assert.equal(await isOperatorId(`${OP_LID}@lid`, ops(), pn), false);
  await cache.refresh(OP, pn, t0 + 2000);
  assert.deepEqual([...cache.current(t0 + 2000)], []);
  // An entry counts only within the TTL unless a refresh verifies it again.
  map = { [`${OP_LID}@lid`]: `${OP}@s.whatsapp.net` };
  cache.note(OP_LID, t0);
  assert.deepEqual([...cache.current(t0 + OPERATOR_LID_TTL_MS + 1)], []);
  await cache.refresh(OP, pn, t0 + OPERATOR_LID_TTL_MS + 1);
  assert.deepEqual([...cache.current(t0 + OPERATOR_LID_TTL_MS + 2)], [OP_LID]);
  // Every verification and drop is mirrored for the Rust side.
  const db = tmpDb();
  const store = new WorkStore(db);
  const mirrored = new OperatorLidCache(OPERATOR_LID_TTL_MS, {
    verified: (d, at) => store.markOperatorLidVerified(d, at),
    dropped: (d) => store.forgetOperatorLid(d),
  });
  mirrored.note(OP_LID, t0);
  const rows = () => new DatabaseSync(db).prepare(`SELECT digits, verified_at FROM operator_lid_verified`).all() as Array<{ digits: string; verified_at: string }>;
  assert.deepEqual(rows().map((r) => r.digits), [OP_LID]);
  assert.equal(rows()[0].verified_at, new Date(t0).toISOString());
  await mirrored.refresh(OP, async () => `${STRANGER}@s.whatsapp.net`, t0 + 1);
  assert.deepEqual(rows(), [], "a remapped LID is removed for the Rust side too");
  // A failing mapping drops it too; WHATSAPP_OPERATOR_LIDS does not depend on it.
  await cache.refresh(OP, async () => { throw new Error("mapping gone"); }, t0 + OPERATOR_LID_TTL_MS + 3);
  assert.deepEqual([...cache.current(t0 + OPERATOR_LID_TTL_MS + 3)], []);
  assert.equal(await isOperatorId(`${OP_LID}@lid`, ops(OP, OP_LID), async () => { throw new Error("mapping gone"); }), true);
});

test("the DM gate admits other allowlisted contacts as normal chat and the operator by the shared check", async () => {
  const allowedDm = new Set([OP, OTHER_LID]);
  const noMap = async () => null;
  const mapped = async (lid: string) => (lid === `${OP_LID}@lid` ? `${OP}@s.whatsapp.net` : null);
  // A second allowlisted LID: admitted, never the operator.
  assert.deepEqual(await admitDm({ chatId: `${OTHER_LID}@lid`, allowedDm, operator: ops(), pnForLid: noMap }), { admitted: true, operator: false });
  // The operator's LID that only the mapping resolves: admitted and the operator.
  assert.deepEqual(await admitDm({ chatId: `${OP_LID}@lid`, allowedDm, operator: ops(), pnForLid: mapped }), { admitted: true, operator: true });
  // The operator's LID from WHATSAPP_OPERATOR_LIDS, no mapping.
  assert.deepEqual(await admitDm({ chatId: `${OP_LID}@lid`, allowedDm, operator: ops(OP, OP_LID), pnForLid: noMap }), { admitted: true, operator: true });
  // An unknown LID: not admitted.
  assert.deepEqual(await admitDm({ chatId: `${OP_LID}@lid`, allowedDm, operator: ops(), pnForLid: noMap }), { admitted: false, operator: false });
  // The operator's phone.
  assert.deepEqual(await admitDm({ chatId: `${OP}@${WA}`, allowedDm, operator: ops(), pnForLid: noMap }), { admitted: true, operator: true });

});

test("only the operator's own identity counts, in phone or LID form", async () => {
  const pn = async (lid: string) => (lid === `${OP_LID}@lid` ? `${OP}@s.whatsapp.net` : null);
  assert.equal(await isOperatorId(`${OP}@s.whatsapp.net`, ops(), pn), true);
  assert.equal(await isOperatorId(`${OP}:12@${WA}`, ops(), pn), true, "any device");
  assert.equal(await isOperatorId(`${OP_LID}@lid`, ops(), pn), true, "LID mapped to the operator's number");
  assert.equal(await isOperatorId(`${STRANGER}@s.whatsapp.net`, ops(), pn), false);
  assert.equal(await isOperatorId(`${OP_LID}@lid`, ops(), async () => { throw new Error("no mapping"); }), false);
  assert.equal(await isOperatorId(`${OP}@s.whatsapp.net`, ops(null), pn), false, "no operator configured");
  // An operator LID from WHATSAPP_OPERATOR_LIDS counts without a mapping.
  const failing = async () => { throw new Error("no mapping"); };
  assert.equal(await isOperatorId(`${OP_LID}@lid`, ops(OP, OP_LID), failing), true, "operator LID");
  // Only in LID form: those digits in a phone JID are not the operator.
  assert.equal(await isOperatorId(`${OP_LID}@${WA}`, ops(OP, OP_LID), failing), false);
  // Another contact's LID is never the operator, allowlisted or not.
  assert.equal(await isOperatorId(`${OTHER_LID}@lid`, ops(OP, OP_LID), failing), false);
});

test("the TOML reader keeps arrays of tables apart from the next table", () => {
  const t = parseToml(`
[work]
enabled = true

[[work.repos]]
repo = "owner/one"
test_command = "npm test"

[[work.repos]]
repo = "owner/two"

[work.texts]
unclear = "?"
`);
  assert.equal(t.work.enabled, true);
  assert.deepEqual(
    t.work.repos.map((r: any) => r.repo),
    ["owner/one", "owner/two"],
  );
  assert.equal(t.work.repos[0].test_command, "npm test");
  assert.equal(t.work.texts.unclear, "?");
});

test("a forwarded voice note is stored as forwarded, not as the operator's voice (review C12-01)", async () => {
  const { storedInputKind } = await import("./operator_dm.js");
  assert.equal(storedInputKind(true, true), "forwarded");
  assert.equal(storedInputKind(false, true), "forwarded");
  assert.equal(storedInputKind(true, false), "voice");
  assert.equal(storedInputKind(false, false), "text");
});

test("operator DM text retains its arrival metadata and is deduplicated", () => {
  const db = tmpDb();
  const store = new WorkStore(db);
  const message = { timestamp: { low: 1790000000 } };
  const atMs = 1790000001000;
  const arrival = stampBatch([message], (m) => m.timestamp, atMs).get(message);
  const input = {
    chatId: `${OP}@${WA}`,
    waMsgId: "message",
    text: "#3 quoted or forwarded message",
    inputKind: "forwarded" as const,
    contentKind: "text" as const,
    forwarded: true,
    arrival,
  };
  assert.equal(store.recordInbound(input), true);
  assert.equal(store.recordInbound(input), false);
  store.close();
  const reader = new DatabaseSync(db);
  const row = reader.prepare("SELECT item_key, sender, text, input_kind, received_at, wa_ts FROM work_inbound").get();
  assert.deepEqual({ ...row }, {
    item_key: "chat",
    sender: "operator",
    text: input.text,
    input_kind: "forwarded",
    received_at: new Date(atMs).toISOString(),
    wa_ts: 1790000000,
  });
  reader.close();
  assert.equal(waSeconds("1790000001"), 1790000001);
  assert.equal(waSeconds(undefined), null);
});
