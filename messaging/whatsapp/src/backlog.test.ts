import {test} from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import {DatabaseSync} from "node:sqlite";
import type {WAMessage} from "@whiskeysockets/baileys";
import {ChatSessionStore} from "./db.js";
import {TurnStore,InboundGate} from "./turn_store.js";
import {SentMessageStore} from "./sent_store.js";
import {acceptIncomingBatch,backlogAdmitted,IncomingBatches,recordIncoming} from "./backlog.js";

const message=(id:string,seconds:number|undefined):WAMessage=>({key:{id,remoteJid:"fixture-chat",fromMe:false},messageTimestamp:seconds,message:{conversation:id}} as WAMessage);
function stores(){
  const root=fs.mkdtempSync(path.join(os.tmpdir(),"wa-backlog-"));const file=path.join(root,"whatsapp.db");
  const sessions=new ChatSessionStore(file),turns=new TurnStore(file),sent=new SentMessageStore(file);
  return {file,turns,sent,close(){turns.close();sent.close();sessions.close();fs.rmSync(root,{recursive:true,force:true});}};
}

test("the 24-hour boundary, older and undated messages use the real ledger without starting a turn",{timeout:5000},()=>{
  const s=stores();const now=200_000_000;
  try {
    assert.equal(backlogAdmitted(message("edge",(now-86_400_000)/1000),s.turns,s.sent,86_400_000,"edge",now),true);
    assert.equal(backlogAdmitted(message("old",(now-86_401_000)/1000),s.turns,s.sent,86_400_000,"old",now),false);
    assert.equal(backlogAdmitted(message("undated",undefined),s.turns,s.sent,86_400_000,"undated",now),false);
    assert.equal(s.turns.beginInbound("fixture-chat","old"),"handled");
    const db=new DatabaseSync(s.file);
    assert.equal(db.prepare("SELECT COUNT(*) AS n FROM whatsapp_backlog").get()?.n,2);
    assert.equal(db.prepare("SELECT COUNT(*) AS n FROM chat_turns").get()?.n,0);
    assert.equal(db.prepare("SELECT COUNT(*) AS n FROM outbound_queue").get()?.n,0);
    assert.equal(db.prepare("SELECT reason FROM whatsapp_backlog WHERE wa_msg_id='undated'").get()?.reason,"missing-timestamp");
    db.close();
  }finally{s.close();}
});

test("seen hand-offs and recorded sends are dropped, but received-only state keeps Rule 13's retry",{timeout:5000},()=>{
  const s=stores(),now=200_000_000;
  try {
    const gate=new InboundGate(s.turns);
    assert.equal(gate.begin("fixture-chat","answered").handle,true);gate.end("fixture-chat","answered",true);
    assert.equal(backlogAdmitted(message("answered",now/1000),s.turns,s.sent,86_400_000,"already answered",now),false);
    const sent=message("sent-record",now/1000);sent.key.fromMe=true;s.sent.record(sent);
    assert.equal(backlogAdmitted(message("sent-record",now/1000),s.turns,s.sent,86_400_000,"recorded send",now),false);
    s.turns.beginInbound("fixture-chat","retry");
    assert.equal(backlogAdmitted(message("retry",now/1000),s.turns,s.sent,86_400_000,"retry",now),true);
    assert.equal(gate.begin("fixture-chat","retry").retry,true);
  }finally{s.close();}
});

test("notify, append and a future offline type share an oldest-first serial queue after open",{timeout:5000},async()=>{
  const seen:string[]=[];
  const incoming=new IncomingBatches(async message=>{seen.push(message.key.id!);});
  const a=incoming.push("append",[message("third",3),message("first",1)]);
  const b=incoming.push("history",[message("second",2)]);
  const c=incoming.push("notify",[message("fourth",4)]);
  await Promise.resolve();assert.deepEqual(seen,[]);
  incoming.opened();await Promise.all([a,b,c]);assert.deepEqual(seen,["first","second","third","fourth"]);
});

test("a later batch joins the sorted queue before the next handler and closing drops pending work",{timeout:5000},async()=>{
  const seen:string[]=[];let release!:()=>void;
  const held=new Promise<void>(resolve=>{release=resolve;});
  const incoming=new IncomingBatches(async message=>{seen.push(message.key.id!);if(message.key.id==="first")await held;});
  incoming.opened();const a=incoming.push("append",[message("third",3),message("first",1)]);await Promise.resolve();
  const b=incoming.push("append",[message("second",2)]);release();await Promise.all([a,b]);assert.deepEqual(seen,["first","second","third"]);
  incoming.closed();const pending=incoming.push("append",[message("not-handled",4)]);incoming.closed();await pending;assert.equal(seen.includes("not-handled"),false);
});

test("a new connection recovers three durable messages left waiting on close", {timeout:5000}, async () => {
  const store = stores();
  try {
    const first = new IncomingBatches(async () => assert.fail("the closed socket started a handler"), error => assert.fail(String(error)), store.turns);
    const messages = [message("one",1), message("two",2), message("three",3)];
    for (const msg of messages) recordIncoming(msg, store.turns);
    const waiting = first.push("append", messages);
    first.closed();
    await waiting;

    const read = new TurnStore(store.file);
    try {
      const seen:string[] = [];
      let finished!: () => void;
      const all = new Promise<void>(done => { finished = done; });
      const second = new IncomingBatches(async msg => {
        seen.push(msg.key.id!);
        if (seen.length === 3) setImmediate(finished);
      }, error => assert.fail(String(error)), read);
      second.opened();
      await all;
      assert.deepEqual(seen,["one","two","three"]);
      assert.deepEqual(read.pendingInbound(),[]);
    } finally { read.close(); }
  } finally { store.close(); }
});

test("the socket admission journals each eligible message before it is scheduled", {timeout:5000}, async () => {
  const store = stores();
  const failed: unknown[] = [];
  try {
    const journal = {
      savePendingInbound(...args: Parameters<TurnStore["savePendingInbound"]>) {
        if (args[1] === "write-refused") throw new Error("fixture journal refused");
        return store.turns.savePendingInbound(...args);
      },
      pendingInbound: () => store.turns.pendingInbound(),
      forgetPendingInbound: (...args: Parameters<TurnStore["forgetPendingInbound"]>) => store.turns.forgetPendingInbound(...args),
    };
    const accepted = await acceptIncomingBatch([
      message("foreign", 1), message("write-refused", 2), message("admitted", 3),
    ], journal, item => item.key.id !== "foreign", error => failed.push(error));
    assert.deepEqual(accepted.map(item => item.key.id), ["admitted"]);
    assert.equal(store.turns.pendingInbound().length, 1);
    assert.equal(failed.length, 1);
  } finally { store.close(); }
});

test("a failed handler leaves its durable input for a successful second connection", {timeout:5000}, async () => {
  const store = stores();
  try {
    const first = new IncomingBatches(async () => { throw new Error("fixture handler failure"); },
      () => {}, store.turns);
    const incoming = [message("retry-me", 1)];
    const accepted = await acceptIncomingBatch(incoming, store.turns,
      () => true, error => assert.fail(String(error)));
    const handled = first.push("notify", accepted);
    first.opened();
    await handled;
    first.closed();
    assert.equal(store.turns.pendingInbound().length, 1);
    let done!: () => void;
    const finished = new Promise<void>(resolve => { done = resolve; });
    const again = new IncomingBatches(async item => {
      assert.equal(item.key.id, "retry-me");
      setImmediate(done);
    }, error => assert.fail(String(error)), store.turns);
    again.opened();
    await finished;
    assert.equal(store.turns.pendingInbound().length, 0);
  } finally { store.close(); }
});
