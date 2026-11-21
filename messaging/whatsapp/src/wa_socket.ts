// ADR-049 S3 fix round, S3-04: every call of a method of the WhatsApp socket
// object is made in this module. Each method is listed here as gated (it
// sends: a permit of the send gate is taken immediately before the call,
// for the call's maximum) or as a read or a local call, with the reason.
// `outward_sites.test.ts` fails for a socket method call anywhere else.

import type { AnyMessageContent, WAMessage, WASocket } from "@whiskeysockets/baileys";
import type { Decision, Permit } from "./swarm_gate.js";

/** The send gate (swarm_gate.ts `permit` bound to the workspace). */
export type Gate = (maxMs: number, key: string) => Promise<Decision>;

/** Every socket method this code calls, and why it is gated or not. */
export const SOCKET_METHODS: Record<string, { class: "gated" | "read" | "local"; why: string }> = {
  sendMessage: { class: "gated", why: "sends a message; the caller holds the permit (the drain's per-send permit, the scripts' gate)" },
  sendPresenceUpdate: { class: "gated", why: "sends a typing or recording indicator (PRESENCE_MAX_MS)" },
  updateMediaMessage: { class: "gated", why: "asks the server to upload a media file again (REUPLOAD_MAX_MS)" },
  groupLeave: { class: "gated", why: "leaves a group (LEAVE_MAX_MS)" },
  groupMetadata: { class: "read", why: "reads a group's members; sends no state" },
  groupFetchAllParticipating: { class: "read", why: "reads the groups this account is in; sends no state" },
  onWhatsApp: { class: "read", why: "asks whether a number has WhatsApp; sends no state" },
  end: { class: "local", why: "closes this process's connection" },
};

export const PRESENCE_MAX_MS = 5_000;
export const REUPLOAD_MAX_MS = 30_000;
export const LEAVE_MAX_MS = 30_000;

/** The refusal of a gated call: it waits at the send gate. */
export class SocketWaits extends Error {
  constructor(text: string) {
    super(text);
    this.name = "SocketWaits";
  }
}

async function gated<T>(gate: Gate | null, maxMs: number, key: string, f: () => Promise<T>): Promise<T> {
  if (!gate) throw new SocketWaits("waits (send gate): no gate");
  const p = await gate(maxMs, key);
  if (!p.granted) throw new SocketWaits(p.text);
  try {
    return await Promise.race([f(), new Promise<never>((_, rej) => setTimeout(() => rej(new Error(`no answer within ${maxMs} ms`)), maxMs))]);
  } finally {
    p.release();
  }
}

/** A message, under the caller's permit (the permit is the proof it took one). */
export function sendMessage(sock: WASocket, jid: string, content: AnyMessageContent, opts: { messageId?: string; quoted?: WAMessage } | undefined, _permit: Permit | "script-gate"): Promise<WAMessage | undefined> {
  return sock.sendMessage(jid, content, opts);
}

/** A presence indicator; nothing when the gate refuses or the link is down. */
export async function sendPresence(sock: WASocket | null, gate: Gate | null, state: "recording" | "composing" | "paused" | "available" | "unavailable", chatId: string): Promise<void> {
  if (!sock) return;
  await gated(gate, PRESENCE_MAX_MS, "wa-presence", () => sock.sendPresenceUpdate(state, chatId)).catch(() => {});
}

/** A media re-upload request. */
export function reuploadMedia(sock: WASocket, gate: Gate | null, msg: WAMessage): Promise<WAMessage> {
  return gated(gate, REUPLOAD_MAX_MS, "wa-reupload", () => sock.updateMediaMessage(msg));
}

/** Leave a group. */
export function leaveGroup(sock: WASocket, gate: Gate | null, jid: string): Promise<void> {
  return gated(gate, LEAVE_MAX_MS, "wa-leave", () => sock.groupLeave(jid));
}

export function groupMetadata(sock: WASocket, jid: string): ReturnType<WASocket["groupMetadata"]> {
  return sock.groupMetadata(jid);
}

export function groupsParticipating(sock: WASocket): ReturnType<WASocket["groupFetchAllParticipating"]> {
  return sock.groupFetchAllParticipating();
}

export function onWhatsApp(sock: WASocket, ...jids: string[]): ReturnType<WASocket["onWhatsApp"]> {
  return sock.onWhatsApp(...jids);
}

export function endSocket(sock: WASocket | null, err?: Error): void {
  sock?.end(err);
}
