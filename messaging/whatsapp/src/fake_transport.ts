// S9's test-only device: all traffic comes from a local script. It has no
// network constructor. Its outbound path is the existing file sender.
import fs from "node:fs";
import path from "node:path";
import { EventEmitter } from "node:events";
import type { WAMessage, WASocket, AnyMessageContent } from "@whiskeysockets/baileys";
import type { OutboundRow } from "./db.js";
import { markedTest } from "./instance.js";
import { fileSender, outboundFilePath } from "./file_transport.js";
import { endSocket, silenceReceiveOnly } from "./wa_socket.js";
import type { DeviceRun } from "./swarm_role.js";

type FakeEvent =
  | {at_ms:number,type:"batch",batch_type:string,messages:WAMessage[]}
  | {at_ms:number,type:"server-ack",id:string}
  | {at_ms:number,type:"open"|"disconnect"};
export interface FakeScript {format:1;events:FakeEvent[];groups?:Record<string,{subject:string;participants:Array<{id:string}>}>;user?:{id:string;lid?:string}}
export interface DeviceObservation {kind:string;mode:"primary"|"receive-only";[field:string]:unknown}
type RawFake={ev:EventEmitter & {destroy():void};ws:EventEmitter & {isClosed:boolean,isConnecting:boolean};end:()=>Promise<void>;user:{id:string};[name:string]:unknown};

export class FakeTransport {
  private raw:RawFake|null=null;
  private kind:"primary"|"receive-only"="primary";
  private pending:Array<{type:string,messages:WAMessage[]}>=[];
  private cursor=0;
  private pendingAcks:string[]=[];
  private timers:Array<ReturnType<typeof setTimeout>>=[];
  private readonly script:FakeScript;
  private readonly fileSend:ReturnType<typeof fileSender>;
  readonly observations:DeviceObservation[]=[];
  readonly logFile:string;
  constructor(readonly workspaceRoot:string,scriptFile:string) {
    if(!markedTest(workspaceRoot))throw Error("the fake WhatsApp transport is only for a test instance");
    const root=fs.realpathSync(workspaceRoot),file=fs.realpathSync(scriptFile);
    if(!file.startsWith(`${root}${path.sep}`))throw Error("the fake script must stay inside its test instance");
    const script=JSON.parse(fs.readFileSync(file,"utf8")) as FakeScript;
    if(script.format!==1||!Array.isArray(script.events))throw Error("unknown fake transport script format");
    let previous=-1;
    for(const event of script.events){
      if(!Number.isSafeInteger(event.at_ms)||event.at_ms<previous||event.at_ms<0||!["batch","server-ack","open","disconnect"].includes(event.type))throw Error("invalid fake transport event");
      if(event.type==="batch"&&(!Array.isArray(event.messages)||typeof event.batch_type!=="string"))throw Error("invalid fake message batch");
      previous=event.at_ms;
    }
    this.script=script;this.fileSend=fileSender(outboundFilePath(workspaceRoot));
    this.logFile=path.join(workspaceRoot,"memory/whatsapp-device.jsonl");
  }
  get mode():"primary"|"receive-only"|"disconnected" {return this.raw?this.kind:"disconnected";}
  private note(kind:string,fields:Record<string,unknown>={}):void {
    const entry={kind,mode:this.kind,...fields};this.observations.push(entry);
    fs.mkdirSync(path.dirname(this.logFile),{recursive:true});fs.appendFileSync(this.logFile,`${JSON.stringify(entry)}\n`,{mode:0o600});
  }
  private create(kind:"primary"|"receive-only"):RawFake {
    if(this.raw)throw Error("this fake device is already connected");
    this.kind=kind;const ev=Object.assign(new EventEmitter(),{destroy:()=>{ev.removeAllListeners();}});const ws=Object.assign(new EventEmitter(),{isClosed:false,isConnecting:true});
    const raw:RawFake={ev,ws,user:this.script.user??{id:"fixture-device"},end:async()=>{
      if(this.raw!==raw)return;
      this.note("disconnect");ws.isClosed=true;ws.isConnecting=false;this.raw=null;ev.emit("connection.update",{connection:"close"});
    }};
    // Deliberately hostile default protocol callbacks: the same silencer
    // used by the real lower-level socket must remove these for a worker.
    ws.on("CB:message",()=>this.note("ack"));
    ws.on("CB:receipt",()=>this.note("ack"));
    ws.on("CB:notification",()=>this.note("store"));
    ws.on("CB:success",()=>{this.note("presence");this.note("store");});
    ev.on("creds.update",()=>this.note("store"));
    raw.sendMessage=async(_jid:string,_content:AnyMessageContent,options?:{messageId?:string})=>{this.note("send");return {key:{id:options?.messageId},messageTimestamp:1} as WAMessage;};
    raw.sendPresenceUpdate=async()=>{this.note("presence");};
    raw.groupMetadata=async(jid:string)=>this.script.groups?.[jid]??{participants:[]};raw.groupFetchAllParticipating=async()=>this.script.groups??{};
    raw.onWhatsApp=async()=>[];raw.groupLeave=async()=>{this.note("group-leave");};raw.updateMediaMessage=async(message:WAMessage)=>message;
    this.raw=raw;
    if(kind==="receive-only")silenceReceiveOnly(raw as unknown as Parameters<typeof silenceReceiveOnly>[0]);
    this.note("connect");
    if(!this.script.events.slice(this.cursor).some(event=>event.type==="open"))queueMicrotask(()=>this.opened(raw));
    return raw;
  }
  private opened(raw:RawFake):void {
    if(this.raw!==raw)return;
    raw.ws.isConnecting=false;raw.ws.emit("CB:success",{});raw.ev.emit("connection.update",{connection:"open"});
    if(this.kind==="primary"){
      const acks=this.pendingAcks;this.pendingAcks=[];for(const id of acks)this.acknowledge(id);
      const pending=this.pending;this.pending=[];
      for(const batch of pending)this.feed("append",batch.messages);
    }
  }
  connect():WASocket {return this.create("primary") as unknown as WASocket;}
  receiveOnly():DeviceRun {
    const raw=this.create("receive-only");
    return {alive:()=>this.raw===raw,end:async()=>{await endSocket(raw as unknown as WASocket);}};
  }
  normalRun():DeviceRun {const raw=this.raw;return {alive:()=>raw!==null&&this.raw===raw,end:async()=>{if(raw)await endSocket(raw as unknown as WASocket);}};}
  feed(type:string,messages:WAMessage[]):void {
    const raw=this.raw;
    if(!raw||raw.ws.isConnecting){this.pending.push({type,messages});return;}
    for(const message of messages)raw.ws.emit("CB:message",message);
    if(this.kind==="receive-only"){this.pending.push({type,messages});raw.ev.emit("messages.upsert",{messages,type});return;}
    raw.ev.emit("messages.upsert",{messages,type});
  }
  acknowledge(id:string):void {
    const raw=this.raw;if(!raw){this.pendingAcks.push(id);return;}
    if(this.kind==="receive-only")this.pendingAcks.push(id);
    raw.ws.emit("CB:receipt",{id});
    raw.ev.emit("messages.update",[{key:{id,fromMe:true},update:{status:2}}]);
  }
  advance(toMs:number):void {
    while(this.cursor<this.script.events.length&&this.script.events[this.cursor].at_ms<=toMs) {
      const event=this.script.events[this.cursor++];
      if(event.type==="batch")this.feed(event.batch_type,event.messages);
      else if(event.type==="server-ack")this.acknowledge(event.id);
      else if(event.type==="open"){if(this.raw)this.opened(this.raw);}
      else if(this.raw)void endSocket(this.raw as unknown as WASocket);
    }
  }
  startScript():void {
    if(this.timers.length)return;
    const events=this.script.events;
    for(const event of events){const timer=setTimeout(()=>this.advance(event.at_ms),event.at_ms);timer.unref();this.timers.push(timer);}
  }
  send=async(jid:string,content:AnyMessageContent,options:{messageId:string;quoted?:WAMessage},row:OutboundRow):Promise<WAMessage>=>{
    if(this.mode!=="primary")throw Error("the fake device has no send path while disconnected or receive-only");
    this.note("send",{id:options.messageId});
    const message=await this.fileSend(jid,content,options,row);
    const text=(content as {text?:unknown}).text;
    return typeof text==="string"?{...message,message:{conversation:text}}:message;
  };
  async stop():Promise<void> {for(const timer of this.timers)clearTimeout(timer);this.timers=[];if(this.raw)await endSocket(this.raw as unknown as WASocket);}
}
