import { normalizeMessageContent, type WAMessage, type proto } from "@whiskeysockets/baileys";

export function extractText(msg: Pick<WAMessage, "message">): string {
  const content = msg.message;
  const document = content?.documentMessage ?? content?.documentWithCaptionMessage?.message?.documentMessage;
  return content?.conversation || content?.extendedTextMessage?.text
    || content?.imageMessage?.caption || content?.videoMessage?.caption
    || document?.caption || "";
}

/** ADR-056: the message to handle for the operator's DM while the chat
 *  session is off. A file inside a wrapper (disappearing messages) is
 *  unwrapped, so it is kept; other content only for the external receiver
 *  (`all`). Otherwise the same object. */
export function unwrapped(msg: WAMessage, all: boolean): WAMessage {
  const content = normalizeMessageContent(msg.message);
  if (!content || content === msg.message) return msg;
  return all || content.documentMessage || content.imageMessage ? { ...msg, message: content } : msg;
}

/** True for a forwarded message of any content type, also inside a wrapper
 *  (a document with a caption). */
export function isForwarded(message: proto.IMessage | null | undefined): boolean {
  return Object.values(normalizeMessageContent(message) ?? {}).some(
    (v) => !!v && typeof v === "object" && !!(v as { contextInfo?: proto.IContextInfo | null }).contextInfo?.isForwarded,
  );
}

export async function retryMessage(
  key: WAMessage["key"],
  lookup: (id: string | null | undefined) => { jid: string; message: proto.IMessage } | undefined,
): Promise<proto.IMessage | undefined> {
  return lookup(key.id)?.message;
}
