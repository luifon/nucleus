import { normalizeMessageContent, type WAMessage, type proto } from "@whiskeysockets/baileys";
import {
  acceptsInboundTarget, acceptsRetryTarget, redirectTestTarget, type TestGroupConfig,
} from "./target_policy.js";

export function extractText(msg: Pick<WAMessage, "message">, unwrap = false): string {
  let content = unwrap ? normalizeMessageContent(msg.message) : msg.message;
  if (unwrap) content = normalizeMessageContent(content?.protocolMessage?.editedMessage) ?? content;
  const document = content?.documentMessage ?? content?.documentWithCaptionMessage?.message?.documentMessage;
  return content?.conversation || content?.extendedTextMessage?.text
    || content?.imageMessage?.caption || content?.videoMessage?.caption
    || document?.caption || "";
}

/** Keep the guard on the dispatcher as well as the socket's batch filter. */
export async function withInboundMessage(
  config: TestGroupConfig, message: WAMessage, receive: (jid: string) => Promise<void>,
): Promise<void> {
  const jid = message.key.remoteJid;
  if (jid && acceptsInboundTarget(config, jid, extractText(message, config.testWhatsApp?.mode === "group"))) await receive(jid);
}

export async function sendPresenceToTarget(
  config: TestGroupConfig | null, target: string, send: (jid: string) => Promise<void>,
): Promise<void> {
  const jid = config ? redirectTestTarget(target, config) : target;
  if (jid) await send(jid);
}

export async function reuploadFromTarget(
  config: TestGroupConfig | null, message: WAMessage, reupload: () => Promise<WAMessage>,
): Promise<WAMessage> {
  if (config && !acceptsInboundTarget(config, message.key.remoteJid, extractText(message, true))) {
    throw new Error("test group transport refused a foreign reupload");
  }
  return reupload();
}

export async function retryMessage(
  config: TestGroupConfig, key: WAMessage["key"],
  lookup: (id: string | null | undefined) => { jid: string; message: proto.IMessage } | undefined,
): Promise<proto.IMessage | undefined> {
  const stored = lookup(key.id);
  if (stored && acceptsRetryTarget(config, key.remoteJid, stored.jid, extractText(stored, config.testWhatsApp?.mode === "group"))) {
    return stored.message;
  }
}
