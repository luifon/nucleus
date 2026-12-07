// Shared operations on the WhatsApp socket.

import makeWASocket, { type AnyMessageContent, type WAMessage, type WASocket, type BaileysEventMap } from "@whiskeysockets/baileys";
export const PRESENCE_MAX_MS = 5_000;
export const REUPLOAD_MAX_MS = 30_000;

async function timed<T>(sock: WASocket, maxMs: number, f: () => Promise<T>): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    const expired = new Promise<never>((_, reject) => {
      timer = setTimeout(() => {
        const error = new Error(`no answer within ${maxMs} ms`);
        try {
          // Closing the local transport is synchronous. The peer's close
          // handshake is outside the permit and need not finish here.
          void disconnectSocket(sock, error).catch(() => {});
        } finally {
          reject(error);
        }
      }, maxMs);
    });
    return await Promise.race([f(), expired]);
  } finally {
    clearTimeout(timer);
  }
}

/** A message, under the caller's permit (the permit is the proof it took one). */
export function sendMessage(sock: WASocket, jid: string, content: AnyMessageContent, opts: { messageId?: string; quoted?: WAMessage } | undefined): Promise<WAMessage | undefined> {
  return sock.sendMessage(jid, content, opts);
}

/** A presence indicator; nothing when the gate refuses or the link is down. */
export async function sendPresence(sock: WASocket | null, state: "recording" | "composing" | "paused" | "available" | "unavailable", chatId: string): Promise<void> {
  if (!sock) return;
  await timed(sock, PRESENCE_MAX_MS, () => sock.sendPresenceUpdate(state, chatId)).catch(() => {});
}

/** A media re-upload request. */
export function reuploadMedia(sock: WASocket, msg: WAMessage): Promise<WAMessage> {
  return timed(sock, REUPLOAD_MAX_MS, () => sock.updateMediaMessage(msg));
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

export function onEvent<K extends keyof BaileysEventMap>(sock:Pick<WASocket,"ev">,event:K,listener:(value:BaileysEventMap[K])=>void):void {
  sock.ev.on(event,listener);
}
export function phoneForLid(sock:WASocket|null,lid:string):Promise<string|null|undefined> {
  return sock?.signalRepository?.lidMapping?.getPNForLID?.(lid)??Promise.resolve(undefined);
}

export function endSocket(sock: Pick<WASocket, "end"> | null, err?: Error): void | Promise<void> {
  return sock?.end(err);
}

/** S9 deadlines close locally, independent of the peer's close response.
 * This is the pinned WebSocketClient's transport, not logout. */
export async function disconnectSocket(sock:Pick<WASocket,"end"|"ws">|null,err?:Error):Promise<void> {
  try {
    return endSocket(sock, err);
  } finally {
    if (sock && !sock.ws.isClosed) {
      const client = sock.ws as unknown as {socket?: {terminate(): void}};
      client.socket?.terminate();
    }
  }
}

export type SocketOptions = Parameters<typeof makeWASocket>[0];

const ownedSockets = new Set<WASocket>();
process.once("exit", () => {
  for (const socket of ownedSockets) endSocket(socket);
});

export function openSocket(options: SocketOptions): WASocket {
  const socket = makeWASocket(options);
  ownedSockets.add(socket);
  onEvent(socket, "connection.update", (update) => {
    if (update.connection === "close") ownedSockets.delete(socket);
  });
  return socket;
}
