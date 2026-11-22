// One-shot ack-sender for the brain-dump planning Claude session.
//
// ADR-005a: when the planning Claude session spawns, its first action is
// to call this script. The script writes a row to outbound_queue; the
// bot's drainer picks it up within ~1s and emits it via Baileys. The
// point is to give the operator a "Claude is alive and starting" signal
// that crosses the process boundary visibly.
//
// Usage (called by Claude via Bash from the workspace root):
//   npx --prefix messaging/whatsapp tsx messaging/whatsapp/src/ack.ts "<body>"
//
// Target is implicit — the first entry of WHATSAPP_BRAINDUMP_GROUP_NAMES.
// The bot's drainer is the only authorized writer to WhatsApp; this
// script never opens Baileys directly (a second Baileys connection from
// the same paired device would knock the bot off, see send.ts).

import path from "node:path";
import { enterInstance } from "./instance.js";
import { loadConfig } from "./config.js";
import { refuseUnlessAllowed } from "./caller_guard.js";
import { ChatSessionStore, OutboundQueueStore } from "./db.js";
import { formatReply } from "./format.js";
import { exitWhileGateClosed } from "./restore_gate.js";
import { enqueueRefusal } from "./target_policy.js";

import { requirePermit } from "./swarm_gate.js";

async function main(): Promise<void> {
  const body = process.argv.slice(2).join(" ").trim();
  if (!body) {
    console.error("usage: ack <message body>");
    process.exit(2);
  }

  // ADR-049: the root this script uses, refused when it differs in kind
  // from the roots it was started in (instance.ts).
  const instance = enterInstance("ack", path.resolve(import.meta.dirname, "..", "..", ".."));
  const workspaceRoot = instance.root;
  // A fenced or restoring workspace takes no row (ADR-047 review M1).
  exitWhileGateClosed(workspaceRoot, "ack");
  // loadConfig loads .env into process.env as a side effect AND resolves
  // the persona (ADR-009) — must happen before reading the display name,
  // otherwise the fallback fires whenever this script is invoked from a
  // context (tmux, npx) where .env hasn't already been sourced.
  const config = loadConfig(workspaceRoot, false);
  // The operator, or the brain-dump planning session (ADR-005a, ADR-033).
  refuseUnlessAllowed("ack", "ack", config.dbPath);
  const personaName = config.personaDisplayName;

  const target = config.brainDumpGroupNames[0];
  if (!target) {
    console.error(
      "ack: WHATSAPP_BRAINDUMP_GROUP_NAMES is empty; nowhere to send",
    );
    process.exit(2);
  }

  // The same target policy as every sending path (target_policy.ts).
  const refused = enqueueRefusal(target, config);
  if (refused) {
    console.error(`ack: target ${JSON.stringify(target)} refused: ${refused}`);
    process.exit(3);
  }

  const permit = await requirePermit(workspaceRoot, 10_000);
  try {
    // ChatSessionStore creates the schema before the queue writer opens.
    new ChatSessionStore(config.dbPath);
    const queue = new OutboundQueueStore(config.dbPath);
    const id = queue.enqueue({
      target,
      body: formatReply(body, personaName),
      source: "braindump-ack",
    });

    console.log(`ack queued (id=${id}, target=${target})`);
  } finally {
    permit.release();
  }
}

void main().catch((error: unknown) => {
  console.error(error instanceof Error ? error.message : String(error));
  process.exitCode = 4;
});
