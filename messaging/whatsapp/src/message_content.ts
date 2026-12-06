import type { WAMessage, proto } from "@whiskeysockets/baileys";

export function extractText(msg: Pick<WAMessage, "message">): string {
  const content = msg.message;
  const document = content?.documentMessage ?? content?.documentWithCaptionMessage?.message?.documentMessage;
  return content?.conversation || content?.extendedTextMessage?.text
    || content?.imageMessage?.caption || content?.videoMessage?.caption
    || document?.caption || "";
}

export async function retryMessage(
  key: WAMessage["key"],
  lookup: (id: string | null | undefined) => { jid: string; message: proto.IMessage } | undefined,
): Promise<proto.IMessage | undefined> {
  return lookup(key.id)?.message;
}
