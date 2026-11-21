// The default test-instance transport (ADR-049 §6 step 2): instead of
// a WhatsApp send, each message the drain would send is appended as one JSON
// line to `memory/whatsapp-outbound.jsonl` (the name `nucleus instance check`
// prints, core/src/instance.rs WHATSAPP_FILE). The drain then marks the row
// sent, so reminders, notices and replies complete end to end. No socket is
// opened. Media rows record the staged file's path; the file is neither
// read, copied nor deleted (the drain's file mode, outbound_drain.ts).
//
// A row is written once (review F9): each line carries the row id and its
// message id, which together are the line's key. The keys already in the
// file are read when the sender is created and every key written is added,
// so a row that was appended but not marked sent (a crash, a failed
// database write) is marked sent at its retry without a second line. The
// file belongs to one copy of the databases: copy them again, start a new
// file.

import fs from "node:fs";
import path from "node:path";
import type { AnyMessageContent, WAMessage } from "@whiskeysockets/baileys";
import type { OutboundRow } from "./db.js";
import { FakeTransport } from "./fake_transport.js";
import { prepareTestGroupSend, type TestGroupConfig } from "./target_policy.js";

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

/** The key of a line: the row id and its message id. */
function lineKey(id: number, msgId: string): string {
  return `${id}:${msgId}`;
}

/** The keys of the lines already in the file. */
function writtenKeys(filePath: string): Set<string> {
  const keys = new Set<string>();
  let text: string;
  try {
    text = fs.readFileSync(filePath, "utf8");
  } catch (e) {
    if ((e as NodeJS.ErrnoException).code === "ENOENT") return keys;
    throw e;
  }
  for (const line of text.split("\n")) {
    if (!line.trim()) continue;
    try {
      const l = JSON.parse(line) as Partial<FileLine>;
      if (typeof l.id === "number" && typeof l.msgId === "string") keys.add(lineKey(l.id, l.msgId));
    } catch {
      // A partly written last line (a crash mid-write) has no key: its row
      // is written again.
    }
  }
  return keys;
}

/** The drain's `send` for a test instance: appends one line (once per row
 *  and message id) and resolves with a message whose key carries the row's
 *  message id. */
export function fileSender(filePath: string, now: () => Date = () => new Date()) {
  const written = writtenKeys(filePath);
  return async (
    jid: string,
    content: AnyMessageContent,
    opts: { messageId: string },
    row: OutboundRow,
  ): Promise<WAMessage> => {
    const key = lineKey(row.id, opts.messageId);
    const at = now();
    const message = {
      key: { id: opts.messageId, remoteJid: jid, fromMe: true },
      messageTimestamp: Math.floor(at.getTime() / 1000),
    } as WAMessage;
    if (written.has(key)) return message;
    const c = content as Record<string, unknown>;
    const body = typeof c.text === "string" ? c.text : typeof c.caption === "string" ? c.caption : "";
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
    written.add(key);
    return message;
  };
}

type Send = (
  jid: string,
  content: AnyMessageContent,
  opts: { messageId: string; quoted?: WAMessage },
  row: OutboundRow,
) => Promise<WAMessage | undefined>;

/** The bot's outbound transport, chosen from its config (review F10): the
 *  file in a test instance, the WhatsApp connection otherwise. index.ts
 *  takes the drain's `send`, its file mode and the start from here. */
export interface Transport {
  mode: "file" | "whatsapp" | "fake" | "group";
  fake?:FakeTransport;
  send: Send;
  /** File mode: run `onFileMode` and never `connect`; else `connect`. */
  start: (onFileMode: () => void) => Promise<void>;
  outboundFile: string;
}

export function botTransport(
  config: { testInstance: boolean; workspaceRoot: string; fakeScript?:string } & TestGroupConfig,
  live: { send: Send; connect: () => Promise<void> },
  scriptedDevice?:FakeTransport,
): Transport {
  const outboundFile = outboundFilePath(config.workspaceRoot);
  if(config.fakeScript){
    if (config.testWhatsApp?.mode === "group") {
      throw new Error("the fake WhatsApp transport and test group mode are mutually exclusive");
    }
    if(!config.testInstance)throw Error("the fake WhatsApp transport requires a test instance");
    const fake=scriptedDevice??new FakeTransport(config.workspaceRoot,config.fakeScript);
    if(fake.workspaceRoot!==config.workspaceRoot)throw Error("the scripted device must belong to this instance");
    return {mode:"fake",fake,send:fake.send,outboundFile,start:()=>live.connect()};
  }
  if (config.testWhatsApp?.mode === "group") {
    // Validate before the existing connection function can be called.
    prepareTestGroupSend("dm", { text: "" }, config);
    return { mode: "group", outboundFile,
      start: () => live.connect(),
      send: (jid, content, opts, row) => {
        const prepared = prepareTestGroupSend(jid, content, config);
        return live.send(prepared.jid, prepared.content, opts, row);
      },
    };
  }
  if (config.testInstance) {
    const send = fileSender(outboundFile);
    return { mode: "file", send, outboundFile, start: async (onFileMode) => onFileMode() };
  }
  return { mode: "whatsapp", send: live.send, outboundFile, start: () => live.connect() };
}
