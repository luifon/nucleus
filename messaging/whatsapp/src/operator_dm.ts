import type { DatabaseSync } from "node:sqlite";
import { openCheckedDb } from "./legacy_state.js";
import { normalizeSenderId } from "./config.js";

/** How an operator message was written. */
export type InputKind = "text" | "voice" | "forwarded";

/** Forwarded messages keep their own kind, including forwarded voice notes. */
export function storedInputKind(spoken: boolean, forwarded: boolean): InputKind {
  if (forwarded) return "forwarded";
  return spoken ? "voice" : "text";
}

/** Who the operator is: `operatorId` is the first WHATSAPP_ALLOWED_DM_JIDS
 *  entry (the phone digits); `operatorLids` are the digits of
 *  WHATSAPP_OPERATOR_LIDS. The rest of the DM allowlist is other contacts
 *  the bot chats with, never the operator. */
export interface OperatorIds {
  operatorId: string | null;
  operatorLids: ReadonlySet<string>;
}

/** True when `jid` (a phone JID, an `@lid` id, a DM chat id, or a bare
 *  number) is the operator: its digits equal the operator's phone digits;
 *  or it is an `@lid` id whose digits are in WHATSAPP_OPERATOR_LIDS; or it
 *  is an `@lid` id whose phone number, from `pnForLid` (the bot's LID
 *  mapping), has the operator's digits. The one rule for every operator
 *  check used for DM admission and recording. */
export async function isOperatorId(
  jid: string,
  op: OperatorIds,
  pnForLid: (lid: string) => Promise<string | null | undefined>,
): Promise<boolean> {
  if (!op.operatorId) return false;
  const digits = normalizeSenderId(jid);
  if (digits && digits === op.operatorId) return true;
  if (jid.endsWith("@lid")) {
    if (digits && op.operatorLids.has(digits)) return true;
    try {
      const pn = await pnForLid(jid);
      if (pn && normalizeSenderId(pn) === op.operatorId) return true;
    } catch {
      // A failed lookup is not the operator.
    }
  }
  return false;
}

/** When a message reached the bot (ADR-036): `atMs`, taken in the
 *  `messages.upsert` handler before any await (so a batch's later message,
 *  or a voice note still being transcribed, keeps its real arrival time),
 *  and `waTs`, WhatsApp's own `messageTimestamp` in seconds when known. A
 *  voice note keeps its time of arrival. */
export interface Arrival {
  atMs: number;
  waTs: number | null;
}

/** WhatsApp's `messageTimestamp` (a number, or a protobuf Long) in
 *  seconds, or null. */
export function waSeconds(ts: unknown): number | null {
  if (typeof ts === "number" && Number.isFinite(ts)) return Math.floor(ts);
  if (ts && typeof ts === "object") {
    const t = ts as { toNumber?: () => number; low?: number };
    if (typeof t.toNumber === "function") return Math.floor(t.toNumber());
    if (typeof t.low === "number") return t.low;
  }
  if (typeof ts === "string" && /^\d+$/.test(ts)) return Number(ts);
  return null;
}

/** The arrival of every message of one `messages.upsert` batch, stamped at
 *  once, before the batch is handled. */
export function stampBatch<T>(messages: readonly T[], tsOf: (m: T) => unknown, nowMs = Date.now()): Map<T, Arrival> {
  const out = new Map<T, Arrival>();
  for (const m of messages) out.set(m, { atMs: nowMs, waTs: waSeconds(tsOf(m)) });
  return out;
}

/** How long a LID the mapping resolved to the operator counts for the
 *  checks that cannot ask the mapping (role lookup, target policy). */
export const OPERATOR_LID_TTL_MS = 10 * 60 * 1000;

/** LIDs the live mapping resolved to the operator, for the synchronous
 *  checks only (ADR-036). An entry counts for `OPERATOR_LID_TTL_MS` after
 *  it was last verified; `refresh` verifies every entry against the live
 *  mapping again (on each inbound message) and drops the ones that no
 *  longer resolve to the operator. The asynchronous checks never read it:
 *  they call the mapping each time (`isOperatorId`). WHATSAPP_OPERATOR_LIDS
 *  entries are not kept here and do not depend on the mapping. */
export class OperatorLidCache {
  private verified = new Map<string, number>();

  /** `persist` mirrors every verification and drop into whatsapp.db
   *  (`operator_lid_verified`), where the Rust side reads it to accept a
   *  task from the operator's LID chat. */
  constructor(
    private readonly ttlMs = OPERATOR_LID_TTL_MS,
    private readonly persist?: { verified: (digits: string, atMs: number) => void; dropped: (digits: string) => void },
  ) {}

  /** A LID (digits) the mapping has just resolved to the operator. */
  note(digits: string, nowMs = Date.now()): void {
    if (!digits) return;
    this.verified.set(digits, nowMs);
    this.persist?.verified(digits, nowMs);
  }

  /** The live check rejected LID `digits`: forget it at once. */
  forget(digits: string): void {
    if (!digits) return;
    this.verified.delete(digits);
    this.persist?.dropped(digits);
  }

  /** The entries verified within the TTL. */
  current(nowMs = Date.now()): Set<string> {
    const out = new Set<string>();
    for (const [d, at] of this.verified) {
      if (nowMs - at < this.ttlMs) out.add(d);
    }
    return out;
  }

  /** Verify every entry against the live mapping; keep and re-date the
   *  ones that still resolve to the operator's phone, drop the others. */
  async refresh(
    operatorId: string | null,
    pnForLid: (lid: string) => Promise<string | null | undefined>,
    nowMs = Date.now(),
  ): Promise<void> {
    for (const d of [...this.verified.keys()]) {
      let ok = false;
      try {
        const pn = await pnForLid(`${d}@lid`);
        ok = !!operatorId && !!pn && normalizeSenderId(pn) === operatorId;
      } catch {
        ok = false;
      }
      if (ok) {
        this.verified.set(d, nowMs);
        this.persist?.verified(d, nowMs);
      } else {
        this.verified.delete(d);
        this.persist?.dropped(d);
      }
    }
  }
}

/** The DM gate: a DM chat is admitted when its digits are in the DM
 *  allowlist (the operator or another contact, as normal chat) or when it
 *  is the operator by `isOperatorId` (a LID the allowlist does not list).
 *  `operator` identifies the DMs eligible for recording. */
export async function admitDm(input: {
  chatId: string;
  allowedDm: ReadonlySet<string>;
  operator: OperatorIds;
  pnForLid: (lid: string) => Promise<string | null | undefined>;
}): Promise<{ admitted: boolean; operator: boolean }> {
  const operator = await isOperatorId(input.chatId, input.operator, input.pnForLid);
  const digits = normalizeSenderId(input.chatId);
  return { admitted: operator || (digits.length > 0 && input.allowedDm.has(digits)), operator };
}

export class WorkStore {
  private db: DatabaseSync;

  constructor(dbPath: string) {
    this.db = openCheckedDb(dbPath);
    this.db.exec(`PRAGMA busy_timeout = 5000;`);
    // Preserve rows from databases created before the inbound table was renamed.
    const exists = (name: string) =>
      this.db.prepare(`SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?`).get(name) !== undefined;
    const legacy = "intake_inbound";
    if (exists(legacy) && !exists("work_inbound")) {
      this.db.exec(`BEGIN IMMEDIATE`);
      try {
        if (exists(legacy) && !exists("work_inbound")) {
          this.db.exec(`ALTER TABLE intake_inbound RENAME TO work_inbound`);
          this.db.exec(`DROP INDEX IF EXISTS idx_intake_inbound_msg`);
        }
        this.db.exec(`COMMIT`);
      } catch (error) {
        this.db.exec(`ROLLBACK`);
        throw error;
      }
    }
    this.db.exec(`
      -- Operator DM messages read by the external chat session.
      CREATE TABLE IF NOT EXISTS work_inbound (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        item_key    TEXT NOT NULL,
        chat_id     TEXT NOT NULL,
        wa_msg_id   TEXT NOT NULL,
        text        TEXT NOT NULL,
        received_at TEXT NOT NULL,
        input_kind  TEXT NOT NULL DEFAULT 'unknown',
        sender      TEXT NOT NULL DEFAULT 'unknown',
        wa_ts       INTEGER
      );
      CREATE UNIQUE INDEX IF NOT EXISTS idx_work_inbound_msg
        ON work_inbound(chat_id, wa_msg_id);

      -- ADR-036: LIDs the bot verified as the operator through the live
      -- LID mapping, with when. The bot writes it; Rust reads it to accept
      -- a task from the operator's LID chat (entries count for 10 minutes).
      CREATE TABLE IF NOT EXISTS operator_lid_verified (
        digits      TEXT PRIMARY KEY,
        verified_at TEXT NOT NULL
      );

    `);
    // A table created before the column existed.
    const cols = (this.db.prepare(`SELECT name FROM pragma_table_info('work_inbound')`).all() as Array<{ name: string }>).map(
      (c) => c.name,
    );
    if (!cols.includes("sender")) this.db.exec(`ALTER TABLE work_inbound ADD COLUMN sender TEXT NOT NULL DEFAULT 'unknown'`);
    if (!cols.includes("wa_ts")) this.db.exec(`ALTER TABLE work_inbound ADD COLUMN wa_ts INTEGER`);
  }

  /** Close this owner connection after a private schema-only migration. */
  close(): void { this.db.close(); }

  /** Store a message after the caller verifies the operator's identity.
   *  A message stored before (the same WhatsApp
   *  id in the same chat) is ignored. Returns true when new. */
  recordInbound(input: {
    chatId: string;
    waMsgId: string;
    text: string;
    inputKind: InputKind;
    /** When the message reached the bot (`Arrival`), not when it was
     *  handled; now when unknown. */
    arrival?: Arrival | null;
    nowMs?: number;
  }): boolean {
    const res = this.db
      .prepare(
        `INSERT OR IGNORE INTO work_inbound (item_key, chat_id, wa_msg_id, text, received_at, input_kind, sender, wa_ts)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)`,
      )
      .run(
        "chat",
        input.chatId,
        input.waMsgId,
        input.text,
        new Date(input.arrival?.atMs ?? input.nowMs ?? Date.now()).toISOString(),
        input.inputKind,
        "operator",
        input.arrival?.waTs ?? null,
      );
    return Number(res.changes) > 0;
  }

  /** Record that the live mapping verified LID `digits` as the operator. */
  markOperatorLidVerified(digits: string, atMs = Date.now()): void {
    this.db
      .prepare(
        `INSERT INTO operator_lid_verified (digits, verified_at) VALUES (?, ?)
         ON CONFLICT(digits) DO UPDATE SET verified_at = excluded.verified_at`,
      )
      .run(digits, new Date(atMs).toISOString());
  }

  /** The live mapping no longer resolves LID `digits` to the operator. */
  forgetOperatorLid(digits: string): void {
    this.db.prepare(`DELETE FROM operator_lid_verified WHERE digits = ?`).run(digits);
  }

}
