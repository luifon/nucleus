// The outbound transport of a test instance (ADR-049 §6 step 2): instead of
// a WhatsApp send, each message the drain would send is appended as one JSON
// line to `memory/whatsapp-outbound.jsonl` (the name `nucleus instance check`
// prints, core/src/instance.rs WHATSAPP_FILE). The drain then marks the row
// sent, so reminders, notices and replies complete end to end. No socket is
// opened. Media rows record the staged file's path; the file is not copied.

import fs from "node:fs";
import path from "node:path";
import type { AnyMessageContent, WAMessage } from "@whiskeysockets/baileys";
import type { OutboundRow } from "./db.js";

export const OUTBOUND_FILE = "whatsapp-outbound.jsonl";

/** `<workspaceRoot>/memory/whatsapp-outbound.jsonl`. */
export function outboundFilePath(workspaceRoot: string): string {
  return path.join(workspaceRoot, "memory", OUTBOUND_FILE);
}

/** One line of the file. */
export interface FileLine {
  time: string;
  id: number;
  target: string;
  jid: string;
  kind: string;
  source: string;
  /** The text as the drain would send it (after the secret filter). */
  body: string;
  msgId: string;
  mediaPath?: string;
}

/** The drain's `send` for a test instance: appends one line and resolves
 *  with a message whose key carries the row's message id. */
export function fileSender(filePath: string, now: () => Date = () => new Date()) {
  return async (
    jid: string,
    content: AnyMessageContent,
    opts: { messageId: string },
    row: OutboundRow,
  ): Promise<WAMessage> => {
    const c = content as Record<string, unknown>;
    const body = typeof c.text === "string" ? c.text : typeof c.caption === "string" ? c.caption : "";
    const at = now();
    const line: FileLine = {
      time: at.toISOString(),
      id: row.id,
      target: row.target,
      jid,
      kind: row.kind,
      source: row.source,
      body,
      msgId: opts.messageId,
      ...(row.mediaPath ? { mediaPath: row.mediaPath } : {}),
    };
    fs.mkdirSync(path.dirname(filePath), { recursive: true });
    fs.appendFileSync(filePath, `${JSON.stringify(line)}\n`, { mode: 0o600 });
    return {
      key: { id: opts.messageId, remoteJid: jid, fromMe: true },
      messageTimestamp: Math.floor(at.getTime() / 1000),
    } as WAMessage;
  };
}
