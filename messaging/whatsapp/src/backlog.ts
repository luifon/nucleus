// S9 adds admission before the unchanged Rule 13 turn engine.
import { proto, type WAMessage } from "@whiskeysockets/baileys";
import type { TurnStore } from "./turn_store.js";
import type { SentMessageStore } from "./sent_store.js";

export function messageSeconds(message:Pick<WAMessage,"messageTimestamp">):number|null {
  const value=Number(message.messageTimestamp);
  return Number.isSafeInteger(value)&&value>0&&value<=Number.MAX_SAFE_INTEGER/1000?value:null;
}
export function backlogAdmitted(message:WAMessage,turns:Pick<TurnStore,"alreadyHandled"|"recordBacklog">,
  sent:Pick<SentMessageStore,"hasMessage">,maxAgeMs:number,preview:string,now=Date.now()):boolean {
  const chat=message.key.remoteJid,id=message.key.id;
  if(!chat||!id)return false;
  if(turns.alreadyHandled(chat,id)||sent.hasMessage(id))return false;
  const seconds=messageSeconds(message);
  if(seconds===null||now-seconds*1000>Math.min(maxAgeMs,86_400_000)) {
    turns.recordBacklog(chat,id,seconds,preview,seconds===null?"missing-timestamp":"older-than-backlog-limit",now);
    return false;
  }
  return true;
}

type InboundJournal = Pick<TurnStore, "savePendingInbound" | "pendingInbound" | "forgetPendingInbound">;

export function recordIncoming(message: WAMessage, journal: InboundJournal): void {
  const chat = message.key.remoteJid;
  const id = message.key.id;
  if (chat && id) journal.savePendingInbound(chat, id, proto.WebMessageInfo.encode(message).finish());
}

/** Journal each admitted message before scheduling it. A refused journal
 * write leaves that message out of the live queue. */
export async function acceptIncomingBatch(
  messages: readonly WAMessage[],
  journal: InboundJournal,
  admits: (message: WAMessage) => boolean | Promise<boolean>,
  failed: (error: unknown) => void,
): Promise<WAMessage[]> {
  const accepted: WAMessage[] = [];
  for (const message of messages) {
    if (!await admits(message)) continue;
    try {
      recordIncoming(message, journal);
      accepted.push(message);
    } catch (error) {
      failed(error);
    }
  }
  return accepted;
}

/** Serial delivery of the oldest currently delivered message first. All
 * batches received before the link/allowlist opens share one sorted queue;
 * batches arriving during a handler join it before the next turn starts. */
export class IncomingBatches {
  private ready=false;
  private busy=false;
  private pending:Array<{message:WAMessage,resolve:()=>void}>=[];
  constructor(
    private readonly handle: (message: WAMessage) => Promise<void>,
    private readonly failed: (error: unknown) => void = () => {},
    private readonly journal?: InboundJournal,
  ) {}

  opened(): void {
    if (this.journal) {
      for (const envelope of this.journal.pendingInbound()) {
        try {
          const message = proto.WebMessageInfo.decode(envelope) as WAMessage;
          if (!this.pending.some((item) =>
            item.message.key.id === message.key.id && item.message.key.remoteJid === message.key.remoteJid,
          )) this.pending.push({ message, resolve: () => {} });
        } catch (error) {
          this.failed(error);
        }
      }
    }
    this.ready = true;
    queueMicrotask(() => { void this.flush(); });
  }
  closed():void {this.ready=false;for(const item of this.pending)item.resolve();this.pending=[];}
  push(_type:string,messages:WAMessage[]):Promise<void> {
    const pending=messages.map(message=>new Promise<void>(resolve=>{this.pending.push({message,resolve});}));
    queueMicrotask(()=>{void this.flush();});
    return Promise.all(pending).then(()=>{});
  }
  private async flush():Promise<void> {
    if(!this.ready||this.busy)return;this.busy=true;
    try {
      while(this.ready&&this.pending.length) {
        this.pending.sort((a,b)=>(messageSeconds(a.message)??-Infinity)-(messageSeconds(b.message)??-Infinity));
        const item=this.pending.shift()!;
        try {
          await this.handle(item.message);
          const { id, remoteJid } = item.message.key;
          if (id && remoteJid) this.journal?.forgetPendingInbound(remoteJid, id);
        } catch (error) {
          this.failed(error);
        } finally {
          item.resolve();
        }
      }
    }finally{this.busy=false;}
  }
}
