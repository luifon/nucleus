// ADR-049 S3 fix round, S3-04: every call of a method of the WhatsApp socket
// object is made in this module. Each method is listed here as gated (it
// sends: a permit of the send gate is taken immediately before the call,
// for the call's maximum) or as a read or a local call, with the reason.
// `outward_sites.test.ts` fails for a socket method call anywhere else.

import makeWASocket, { DEFAULT_CONNECTION_CONFIG, Browsers, useMultiFileAuthState, type AnyMessageContent, type WAMessage, type WASocket, type BaileysEventMap } from "@whiskeysockets/baileys";
import { makeSocket } from "@whiskeysockets/baileys/lib/Socket/socket.js";
import { deserialize, serialize } from "node:v8";
import { performance } from "node:perf_hooks";
import type { ClockSource } from "./swarm_gate.js";
import { binaryClock, connectionRole, permit, readSettings } from "./swarm_gate.js";
import { deviceDirectory, linkedDevice, tryDeviceGuard } from "./device_guard.js";
import type { DeviceRun } from "./swarm_role.js";
import { gateClosed } from "./restore_gate.js";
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
  terminate: { class: "local", why: "cuts this process's transport after end, so a role deadline never waits for a peer's close handshake; it never unlinks the device" },
  on: { class: "local", why: "registers a handler; it sends nothing" },
  prependOnceListener: { class: "local", why: "installs the primary stream deadline before the library handles the open event" },
  eventNames: { class: "local", why: "lists local protocol handlers for the silent worker connection" },
  removeAllListeners: { class: "local", why: "disables decoded protocol handlers before a worker authenticates" },
  destroy: { class: "local", why: "disables the entire application event buffer and every application handler of a worker connection" },
  getPNForLID: { class: "read", why: "reads the connection's cached LID/phone mapping" },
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

async function gated<T>(sock: WASocket, gate: Gate | null, maxMs: number, key: string, f: () => Promise<T>): Promise<T> {
  if (!gate) throw new SocketWaits("waits (send gate): no gate");
  const p = await gate(maxMs, key);
  if (!p.granted) throw new SocketWaits(p.text);
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    const expired = new Promise<never>((_, reject) => {
      timer = setTimeout(() => {
        const error = new Error(`no answer within ${p.maxMs} ms`);
        try {
          // Closing the local transport is synchronous. The peer's close
          // handshake is outside the permit and need not finish here.
          void disconnectSocket(sock, error).catch(() => {});
        } finally {
          reject(error);
        }
      }, p.maxMs);
    });
    return await Promise.race([f(), expired]);
  } finally {
    clearTimeout(timer);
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
  await gated(sock, gate, PRESENCE_MAX_MS, "wa-presence", () => sock.sendPresenceUpdate(state, chatId)).catch(() => {});
}

/** A media re-upload request. */
export function reuploadMedia(sock: WASocket, gate: Gate | null, msg: WAMessage): Promise<WAMessage> {
  return gated(sock, gate, REUPLOAD_MAX_MS, "wa-reupload", () => sock.updateMediaMessage(msg));
}

/** Leave a group. */
export function leaveGroup(sock: WASocket, gate: Gate | null, jid: string): Promise<void> {
  return gated(sock, gate, LEAVE_MAX_MS, "wa-leave", () => sock.groupLeave(jid));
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

export type SocketOptions=Parameters<typeof makeWASocket>[0];
export interface SocketTiming { now():number; after(ms:number,run:()=>void):()=>void }
const socketTiming:SocketTiming={now:()=>performance.now(),after:(ms,run)=>{const timer=setTimeout(run,ms);timer.unref();return()=>clearTimeout(timer);}};
/** A bounded local window; tests inject a clock, never an external transport. */
export function socketWindow(ms:number,expired:()=>void,timing:SocketTiming=socketTiming):()=>void {
  if(!Number.isFinite(ms)||ms<=0)throw Error("the socket window must be positive and bounded");
  return timing.after(ms,expired);
}
export interface SocketRuntime { timing:SocketTiming; createPrimary?:(options:SocketOptions)=>WASocket; createReceiveOnly?:(options:Parameters<typeof makeSocket>[0])=>ReturnType<typeof makeSocket> }

const ownedSockets=new Set<Pick<WASocket,"end">>();
process.once("exit",()=>{for(const owned of ownedSockets){try{endSocket(owned);}catch{}}});

/** Connecting is itself an outward act. Its permit covers the handshake;
 * the resident's renewable role lease covers the connected lifetime. */
export async function openSocket(options:SocketOptions,gate:Gate,maxMs:number,runtime:SocketRuntime={timing:socketTiming}):Promise<WASocket> {
  const started=runtime.timing.now();const grant=await gate(maxMs,"wa-connect");
  if(!grant.granted)throw new SocketWaits(grant.text);
  const remaining=grant.deadlineMs===null?Infinity:maxMs-(runtime.timing.now()-started);
  if(remaining<=0){grant.release();throw new SocketWaits("the connection permit expired before opening");}
  let sock:WASocket;
  try{sock=runtime.createPrimary?runtime.createPrimary(options):makeWASocket(options);}catch(error){grant.release();throw error;}
  ownedSockets.add(sock);
  onEvent(sock,"connection.update",update=>{if(update.connection==="close")ownedSockets.delete(sock);});
  if(grant.deadlineMs===null){grant.release();return sock;}
  let done=false;
  const release=()=>{if(done)return;done=true;cancelTimer();grant.release();};
  const cancelTimer=socketWindow(remaining,()=>{void disconnectSocket(sock,new Error("the connection handshake exceeded its permit")).catch(()=>{});release();},runtime.timing);
  onEvent(sock,"connection.update",update=>{if(update.connection==="open"||update.connection==="close")release();});
  return sock;
}

export function openScriptSocket(options:SocketOptions,ws:string,bin:string|null):Promise<WASocket> {
  const settings=readSettings(ws);
  return openSocket(options,(max,key)=>permit(ws,binaryClock(bin??"nucleus",ws),max,key),Math.min(settings?.whatsappConnectTimeoutMs??30_000,settings?.actMaxMs??40_000));
}

/** Guard the pinned client's WebSocket. Baileys captures its own send
 * method when creating the socket, so the check must live below it. */
export function guardTransport(sock: WASocket, active: () => boolean): void {
  type Stream = import("node:net").Socket;
  type WebSocket = {
    send(data: string | Uint8Array, callback?: (error?: Error) => void): void;
    _socket?: Stream;
  };
  const { socket } = sock.ws as unknown as { socket?: WebSocket };
  if (!socket) throw new Error("the primary transport is unavailable");
  const expired = () => new Error("connection closed: the transport permit expired");
  const send = socket.send.bind(socket);
  socket.send = (data, callback) => {
    if (active()) send(data, callback);
    else callback?.(expired());
  };
  // A frame accepted by WebSocket can still be waiting on compression.
  // Check again when it reaches the stream, before Node queues the write.
  const guardStream = () => {
    const stream = socket._socket;
    if (!stream) return;
    const write = stream.write.bind(stream);
    stream.write = ((...args: Parameters<Stream["write"]>) => {
      if (active()) return write(...args);
      const callback = args.find(arg => typeof arg === "function");
      callback?.(expired());
      return false;
    }) as Stream["write"];
  };
  if (socket._socket) guardStream();
  else sock.ws.prependOnceListener("open", guardStream);
}

type BaseSocket=ReturnType<typeof makeSocket>;
/** The pinned lower-level socket has no message receiver, but its login
 * callbacks upload keys, send active/presence frames and store LID state.
 * Remove every decoded-node callback except local error/close handling,
 * and its credential-update callback, before the asynchronous handshake.
 * Only Noise/login and transport keepalive remain. No socket escapes. */
export function silenceReceiveOnly(sock:BaseSocket):void {
  for(const event of sock.ws.eventNames()) {
    if(typeof event==="string"&&event.startsWith("CB:")&&!["CB:stream:error","CB:failure","CB:xmlstreamend"].includes(event))sock.ws.removeAllListeners(event);
  }
  sock.ev.destroy();
}

/** D-S9.1: authenticates an already-linked worker device, with no message,
 * receipt, read, presence, credential-save or application-storage handler.
 * There is deliberately no Gate argument and no sending interface. */
export async function receiveOnlyDevice(ws:string,clock:ClockSource,
  options:Omit<SocketOptions,"auth"|"version"|"browser">,
  version:()=>Promise<SocketOptions["version"]>,runtime:SocketRuntime={timing:socketTiming}):Promise<DeviceRun|null> {
  const settings=readSettings(ws);
  if(gateClosed(ws)!==null||!settings?.enabled||!linkedDevice(ws)||await connectionRole(ws,clock)!=="worker")return null;
  const owner=tryDeviceGuard(ws,"device");if(!owner)return null;
  const started=runtime.timing.now();let ended=false;let sock:BaseSocket|null=null;let closing:Promise<void>|null=null;
  let completeLogin: (success: boolean) => void = () => {};
  const authenticated = new Promise<boolean>(resolve => { completeLogin = resolve; });
  const stop=():Promise<void>=>{
    if(closing)return closing;ended=true;
    completeLogin(false);
    closing=(async()=>{try{await disconnectSocket(sock);}finally{owner.release();}})();return closing;
  };
  let expireSetup:()=>void=()=>{};
  const expired=new Promise<null>(resolve=>{expireSetup=()=>resolve(null);});
  const cancelTimer=socketWindow(settings.whatsappKeepaliveForMs,()=>{void stop().catch(()=>{});expireSetup();},runtime.timing);
  try {
    const setup=await Promise.race([(async()=>{const {state}=await useMultiFileAuthState(deviceDirectory(ws));const currentVersion=await version();return {state,currentVersion};})(),expired]);
    if(setup===null){await stop();return null;}
    const {state,currentVersion}=setup;
    if(ended||runtime.timing.now()-started>=settings.whatsappKeepaliveForMs||await connectionRole(ws,clock)!=="worker"){cancelTimer();await stop();return null;}
    const auth={creds:deserialize(serialize(state.creds)),keys:{get:state.keys.get,set:async()=>{}}};
    const config={...DEFAULT_CONNECTION_CONFIG,...options,auth,version:currentVersion??DEFAULT_CONNECTION_CONFIG.version,browser:Browsers.macOS("Chrome"),markOnlineOnConnect:false,syncFullHistory:false,
      connectTimeoutMs:Math.min(settings.whatsappConnectTimeoutMs,settings.whatsappKeepaliveForMs)};
    sock=runtime.createReceiveOnly?runtime.createReceiveOnly(config):makeSocket(config);
    silenceReceiveOnly(sock);
    // Observe authentication without the removed application callbacks.
    sock.ws.once("CB:success", () => completeLogin(true));
    sock.ws.once("close", () => completeLogin(false));
    return { authenticated, alive:()=>!ended&&!sock!.ws.isClosed,end:async()=>{cancelTimer();await stop();} };
  }catch(error){cancelTimer();await stop();throw error;}
}
