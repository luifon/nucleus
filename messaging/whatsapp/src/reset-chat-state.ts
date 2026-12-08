// One-shot operator tool: clear the membership-tripwire baselines after
// a bot-identity change (e.g., re-pairing under a new phone number).
// Next inbound message in each group records a fresh baseline from
// whatever WhatsApp currently reports as the participant set.

import { openCheckedDb } from "./legacy_state.js";
import { enterInstance } from "./instance.js";
import path from "node:path";

// ADR-049: the root this script uses, refused on a mix of kinds (instance.ts).
const workspaceRoot = enterInstance("reset-chat-state", path.resolve(import.meta.dirname, "..", "..", "..")).root;
const dbPath = path.join(workspaceRoot, "memory/whatsapp.db");

const db = openCheckedDb(dbPath);
const before = db.prepare("SELECT chat_id, disabled FROM chat_state").all();
db.prepare("DELETE FROM chat_state").run();
console.log(JSON.stringify({ cleared: before.length, before }, null, 2));
db.close();
