import {test} from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import type {WAMessage} from "@whiskeysockets/baileys";
import {FakeTransport} from "./fake_transport.js";
import {botTransport,outboundFilePath} from "./file_transport.js";
import type {OutboundRow} from "./db.js";
import * as wa from "./wa_socket.js";

function fixture(testInstance=true,events:unknown[]=[]){
  const root=fs.mkdtempSync(path.join(os.tmpdir(),"wa-fake-"));fs.writeFileSync(path.join(root,"nucleus.toml"),`[instance]\ntest=${testInstance}\n`);
  const script=path.join(root,"device.json");fs.writeFileSync(script,JSON.stringify({format:1,events}));
  return {root,script,close:()=>fs.rmSync(root,{recursive:true,force:true})};
}
const message:WAMessage={key:{id:"fixture-message",remoteJid:"fixture-chat",fromMe:false},messageTimestamp:1,message:{conversation:"fixture"}} as WAMessage;
const row={id:1,target:"fixture-chat",body:"reply",source:"fixture",enqueuedAt:"now",attempts:0,kind:"text",mediaPath:null,mimetype:null,filename:null,quotedJson:null,msgId:"reply-id"} as OutboundRow;

test("a scripted device and its fake mode cannot be selected on a live instance",{timeout:5000},()=>{
  const f=fixture(false);try {
    assert.throws(()=>new FakeTransport(f.root,f.script),/only for a test instance/);
    assert.throws(()=>botTransport({testInstance:false,workspaceRoot:f.root,fakeScript:f.script},{send:async()=>undefined,connect:async()=>{assert.fail("a live connection")}}),/requires a test instance/);
  }finally{f.close();}
});

test("the local script delivers notify, append and server acknowledgements without a network transport",{timeout:5000},async()=>{
  const f=fixture(true,[{at_ms:0,type:"batch",batch_type:"notify",messages:[message]},{at_ms:1,type:"batch",batch_type:"append",messages:[message]},{at_ms:2,type:"server-ack",id:"reply-id"}]);
  const fake=new FakeTransport(f.root,f.script);const batches:string[]=[];const acks:string[]=[];
  const fetch=globalThis.fetch;globalThis.fetch=()=>{throw Error("fake devices must never use the network")};
  try {
    const sock=fake.connect();wa.onEvent(sock,"messages.upsert",batch=>batches.push(batch.type));
    wa.onEvent(sock,"messages.update",updates=>{for(const update of updates)acks.push(update.key.id!);});
    await Promise.resolve();fake.advance(2);assert.deepEqual(batches,["notify","append"]);assert.deepEqual(acks,["reply-id"]);
    await fake.send("fixture-chat",{text:"reply"},{messageId:"reply-id"},row);
    await fake.send("fixture-chat",{text:"reply"},{messageId:"reply-id"},row);
    assert.equal(fs.readFileSync(outboundFilePath(f.root),"utf8").trim().split("\n").length,1,"the existing file sender retains retry idempotency");
  }finally{globalThis.fetch=fetch;await fake.stop();f.close();}
});

test("the weekly device removes hostile default handlers and exposes no send path",{timeout:5000},async()=>{
  const f=fixture();const fake=new FakeTransport(f.root,f.script);
  try {
    const weekly=fake.receiveOnly();await Promise.resolve();fake.feed("notify",[message]);fake.feed("append",[message]);fake.acknowledge("reply-id");
    await assert.rejects(fake.send("fixture-chat",{text:"forbidden"},{messageId:"reply-id"},row),/no send path/);
    assert.equal(fs.existsSync(outboundFilePath(f.root)),false);
    assert.equal(fs.existsSync(path.join(f.root,"memory/whatsapp.db")),false);
    await weekly.end();assert.deepEqual(fake.observations.map(event=>event.kind),["connect","disconnect"]);
    assert.ok(fake.observations.every(event=>event.mode==="receive-only"));
    const batches:string[]=[];const sock=fake.connect();wa.onEvent(sock,"messages.upsert",batch=>batches.push(batch.type));await Promise.resolve();
    assert.deepEqual(batches,["append","append"],"the silent connection did not acknowledge away the future primary's deliveries");
  }finally{await fake.stop();f.close();}
});

test("the fake script remains inside its own test instance",{timeout:5000},()=>{
  const a=fixture(),b=fixture();try{assert.throws(()=>new FakeTransport(a.root,b.script),/inside its test instance/);}finally{a.close();b.close();}
});

test("receive-only callback removal is audited against the pinned library version",{timeout:5000},()=>{
  const file=path.resolve(import.meta.dirname,"../node_modules/@whiskeysockets/baileys/package.json");
  assert.equal(JSON.parse(fs.readFileSync(file,"utf8")).version,"7.0.0-rc14","inspect the lower-level socket before changing the receive-only transport");
});
