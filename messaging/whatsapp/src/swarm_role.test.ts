import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { connectsOnThisNode } from "./swarm_role.js";
import { ANSWER_FILE, PROMISE_FILE, OUTAGE_FILE, type ClockSource } from "./swarm_gate.js";

const cases = JSON.parse(fs.readFileSync(path.resolve(import.meta.dirname, "../../../core/fixtures/swarm-permit-cases.json"), "utf8")).cases;
function fixture(name: string) {
  const c=cases.find((c: {name:string})=>c.name===name);assert.ok(c,name);
  const ws=fs.mkdtempSync(path.join(os.tmpdir(),"wa-role-"));const s=c.settings;
  fs.writeFileSync(path.join(ws,"nucleus.toml"),`[swarm]\nenabled = ${s.enabled}\ndecider_key = "${s.decider_key}"\nsend_margin = "${s.send_margin}"\nact_max = "${s.act_max}"\nreport_every = "5s"\nrequest_timeout = "3s"\npromise_for = "${s.promise_for}"\npromise_grace = "${s.promise_grace}"\noutage_path = ${s.outage_path}\n[nodes]\nname = "${s.node}"\n[instance]\ntest = ${s.test}\n`);
  fs.mkdirSync(path.join(ws,"memory/swarm"),{recursive:true});
  for(const [file,text] of [[ANSWER_FILE,c.files.answer],[PROMISE_FILE,c.files.promise],[OUTAGE_FILE,c.files.outage]])if(text!==null)fs.writeFileSync(path.join(ws,file),text);
  const clock:ClockSource=async()=>({nowMs:c.clock.now_ms,bootId:c.clock.boot_id});
  return {ws,clock,close:()=>fs.rmSync(ws,{recursive:true,force:true})};
}
for(const name of ["an answer that names another node","primary whose answer expired"]) {
  test(`the S7 connection hook refuses ${name}`,{timeout:5000},async()=>{
    const f=fixture(name);try {
      const hook=connectsOnThisNode as unknown as (ws:string,clock:ClockSource,maxMs:number)=>Promise<boolean>;
      assert.equal(await hook(f.ws,f.clock,0),false);
    }finally{f.close();}
  });
}
test("with swarm off the connection hook preserves the previous behavior",{timeout:5000},async()=>{
  const f=fixture("swarm off: allowed without a deadline");try {
    const hook=connectsOnThisNode as unknown as (ws:string,clock:ClockSource,maxMs:number)=>Promise<boolean>;
    assert.equal(await hook(f.ws,async()=>{throw Error("off must not ask the clock")},0),true);
  }finally{f.close();}
});

import { generateKeyPairSync, sign } from "node:crypto";
import { RoleResident, type RoleScheduler, type DeviceRun } from "./swarm_role.js";
import { connectionRole } from "./swarm_gate.js";
import { guardTransport } from "./wa_socket.js";
import type { WASocket } from "@whiskeysockets/baileys";

function roleWorld() {
  const ws=fs.mkdtempSync(path.join(os.tmpdir(),"wa-resident-"));
  const keys=generateKeyPairSync("ed25519");const pub=(keys.publicKey.export({type:"spki",format:"der"}) as Buffer).subarray(-32).toString("base64");
  fs.mkdirSync(path.join(ws,"memory/swarm"),{recursive:true});
  fs.writeFileSync(path.join(ws,"nucleus.toml"),`[swarm]\nenabled=true\ndecider_key="${pub}"\nsend_margin="1s"\nact_max="5s"\nreport_every="1s"\nrequest_timeout="1s"\nrole_watch_every="1s"\nwhatsapp_keepalive_every="4s"\nwhatsapp_keepalive_for="1s"\n[nodes]\nname="node-a"\n[instance]\ntest=true\n`);
  let boot=1_000_000,wall=1_000_000,uptime=0,calls=0,next=0;const timeouts=new Map<number,{at:number,run:()=>void}>();
  const timers:RoleScheduler={now:()=>uptime,after:(ms,run)=>{const id=++next;timeouts.set(id,{at:uptime+ms,run});return()=>{timeouts.delete(id);};},repeat:()=>()=>{}};
  const clock:ClockSource=async()=>{calls++;return {nowMs:boot,bootId:"s9-boot",settingsOk:true};};
  function name(primary:string|null,validity=60_000) {
    const answer=JSON.stringify({to:"node-a",seq:1,instance_kind:"test",primary,term:1,validity_ms:validity,list_version:"s9",nodes:[],as_of_wall:wall});
    const sig=sign(null,Buffer.from(`nucleus-swarm-answer-test-v1\n${answer}`),keys.privateKey).toString("base64");
    fs.writeFileSync(path.join(ws,ANSWER_FILE),JSON.stringify({format:1,answer:{body:answer,sig},sent_at_boot_ms:boot,boot_id:"s9-boot",highest_term:1,sent_at_wall:wall,received_at_wall:wall}));
  }
  async function advance(ms:number,asleep=0) {boot+=ms;wall+=ms;uptime+=ms-asleep;for(const [id,item] of [...timeouts])if(item.at<=uptime){timeouts.delete(id);item.run();}await Promise.resolve();await Promise.resolve();}
  const events:string[]=[];
  const start=(kind:string):DeviceRun=>{let alive=true;events.push(`connect:${kind}`);return {alive:()=>alive,end:async()=>{if(alive){alive=false;events.push(`disconnect:${kind}`);}}};};
  return {ws,timers,clock,name,advance,events,start,wall:()=>wall,calls:()=>calls,close:()=>fs.rmSync(ws,{recursive:true,force:true})};
}

test("a worker's weekly connection takes no permit, is bounded and survives a resident restart",{timeout:5000},async()=>{
  const w=roleWorld();w.name("node-b");
  const devices={primary:async()=>w.start("primary"),receiveOnly:async()=>w.start("receive-only"),linked:()=>true};
  let resident=new RoleResident(w.ws,devices,w.clock,w.timers,w.wall);
  try {
    await resident.tick();assert.equal(resident.mode,"receive-only");assert.equal(w.calls(),1,"only the read-only role view: no send-permit clock reads");
    assert.equal(fs.existsSync(path.join(w.ws,PROMISE_FILE)),false);assert.equal(fs.existsSync(path.join(w.ws,"memory/swarm/long-acts")),false);
    await w.advance(1000);assert.equal(resident.mode,"disconnected");await resident.stop();
    resident=new RoleResident(w.ws,devices,w.clock,w.timers,w.wall);await resident.tick();assert.equal(resident.mode,"disconnected");
    await w.advance(3000);w.name("node-b");await resident.tick();assert.equal(resident.mode,"receive-only");
    w.name("node-a");await resident.tick();assert.equal(resident.mode,"primary");
    assert.deepEqual(w.events.slice(-2),["disconnect:receive-only","connect:primary"],"stop the worker connection before opening this device as primary");
    await w.advance(1000);assert.equal(resident.mode,"disconnected","an unrenewed connection ends within one watch period");
  } finally{await resident.stop();w.close();}
});

test("a fresh answer naming this node never takes the receive-only exception, even under a promise",{timeout:5000},async()=>{
  const w=roleWorld();w.name("node-a");
  fs.writeFileSync(path.join(w.ws,PROMISE_FILE),JSON.stringify({format:1,boot_id:"s9-boot",made_at_boot_ms:1_000_000,length_ms:60_000,to:"node-b",to_term:1}));
  const resident=new RoleResident(w.ws,{primary:async()=>w.start("primary"),receiveOnly:async()=>w.start("receive-only"),linked:()=>true},w.clock,w.timers,w.wall);
  try{assert.equal(await connectionRole(w.ws,w.clock),"named");await resident.tick();assert.equal(resident.mode,"disconnected");assert.deepEqual(w.events,[]);}finally{await resident.stop();w.close();}
});

test("demotion closes the primary before any worker connection and unknown roles connect nothing",{timeout:5000},async()=>{
  const w=roleWorld();w.name("node-a");
  const resident=new RoleResident(w.ws,{primary:async()=>w.start("primary"),receiveOnly:async()=>w.start("receive-only"),linked:()=>true},w.clock,w.timers,w.wall);
  try {
    await resident.tick();assert.equal(resident.mode,"primary");w.name("node-b");await resident.tick();
    assert.deepEqual(w.events,["connect:primary","disconnect:primary","connect:receive-only"]);
    fs.writeFileSync(path.join(w.ws,ANSWER_FILE),"broken");await resident.tick();assert.equal(resident.mode,"disconnected");
    const before=w.events.length;await resident.tick();assert.equal(w.events.length,before);
  }finally{await resident.stop();w.close();}
});

test("a missing device never starts a primary runtime or a weekly authentication",{timeout:5000},async()=>{
  const w=roleWorld();w.name("node-a");
  const resident=new RoleResident(w.ws,{primary:async()=>w.start("primary"),receiveOnly:async()=>w.start("receive-only"),linked:()=>false},w.clock,w.timers,w.wall);
  try{await resident.tick();w.name("node-b");await resident.tick();assert.deepEqual(w.events,[]);}finally{await resident.stop();w.close();}
});

test("an unreadable weekly schedule never invents a recent connection or bypasses an unknown role",{timeout:5000},async()=>{
  const w=roleWorld();const dir=path.join(w.ws,"messaging/whatsapp/auth");fs.mkdirSync(dir,{recursive:true});
  const schedule=path.join(dir,"keepalive.json");fs.writeFileSync(schedule,"broken");const warnings:string[]=[];
  const resident=new RoleResident(w.ws,{primary:async()=>w.start("primary"),receiveOnly:async()=>w.start("receive-only"),linked:()=>true,log:message=>warnings.push(message)},w.clock,w.timers,w.wall);
  try {
    await resident.tick();assert.deepEqual(w.events,[]);assert.equal(fs.readFileSync(schedule,"utf8"),"broken");
    assert.match(warnings[0],/no recent attempt is known/);
    w.name("node-b");await resident.tick();assert.equal(resident.mode,"receive-only");
    assert.equal(JSON.parse(fs.readFileSync(schedule,"utf8")).at_wall,w.wall(),"only a real new attempt supplies the persisted time");
  }finally{await resident.stop();w.close();}
});

test("a failed weekly login retries sooner than an authenticated login", {timeout:5000}, async () => {
  const w = roleWorld();
  w.name("node-b");
  let attempts = 0;
  const resident = new RoleResident(w.ws, {
    primary: async () => w.start("primary"),
    receiveOnly: async () => ++attempts === 1 ? null : w.start("receive-only"),
    linked: () => true,
  }, w.clock, w.timers, w.wall);
  try {
    await resident.tick();
    assert.equal(attempts, 1);
    await w.advance(1000);
    await resident.tick();
    assert.equal(attempts, 1);
    await w.advance(1000);
    await resident.tick();
    assert.equal(attempts, 2);
    assert.equal(resident.mode, "receive-only");
  } finally {
    await resident.stop();
    w.close();
  }
});

test("the role watchdog abandons a hung first clock and polls fresh state again", {timeout:1500}, async()=>{
  const w=roleWorld();const warnings:string[]=[];let ready=0;
  let finish!: (value:Awaited<ReturnType<ClockSource>>)=>void;
  let first=true;
  const clock:ClockSource=()=>first?(first=false,new Promise(resolve=>{finish=resolve;})):w.clock();
  const resident=new RoleResident(w.ws,{primary:async()=>w.start("primary"),receiveOnly:async()=>null,linked:()=>true,
    ready:()=>ready++,log:message=>warnings.push(message)},clock,w.timers,w.wall);
  try {
    const stuck=resident.tick();await w.advance(21_000);await stuck;
    assert.match(warnings[0],/abandoned tick 1 after 21000 ms/);
    w.name("node-a");await resident.tick();assert.equal(ready,1);
    finish(await w.clock());await new Promise(resolve=>setImmediate(resolve));
    assert.equal(ready,1,"a late clock cannot resume the abandoned tick");
    await resident.tick();
    assert.equal(warnings.filter(line=>line.includes("role named; primary")).length,1,"unchanged state is logged once");
  }finally{await resident.stop();w.close();}
});

test("the role watchdog closes a device returned after its tick was abandoned", {timeout:1500}, async()=>{
  const w=roleWorld();w.name("node-b");let finish!:(value:DeviceRun)=>void;
  const resident=new RoleResident(w.ws,{primary:async()=>w.start("primary"),receiveOnly:()=>new Promise(resolve=>{finish=resolve;}),linked:()=>true},w.clock,w.timers,w.wall);
  try {
    const stuck=resident.tick();await new Promise(resolve=>setImmediate(resolve));
    await w.advance(21_000);await stuck;
    w.name("node-a");await resident.tick();assert.equal(resident.mode,"primary");
    finish(w.start("late-worker"));await new Promise(resolve=>setImmediate(resolve));
    assert.deepEqual(w.events.slice(-2),["connect:late-worker","disconnect:late-worker"]);
    assert.equal(resident.mode,"primary");
  }finally{await resident.stop();w.close();}
});

for(const initial of ["missing-answer","other","expired","missing-directory"]){
  test(`a resident wakes after an atomic answer replacement from ${initial}`, {timeout:1500}, async()=>{
    const w=roleWorld();let ready=0;
    const resident=new RoleResident(w.ws,{primary:async()=>w.start("primary"),receiveOnly:async()=>null,linked:()=>true,ready:()=>ready++},w.clock,w.timers,w.wall);
    try {
      if(initial==="other")w.name("node-b");
      if(initial==="expired"){w.name("node-a",1000);await w.advance(2000);}
      if(initial==="missing-directory")fs.rmSync(path.join(w.ws,"memory/swarm"),{recursive:true});
      await resident.tick();assert.equal(ready,0);
      fs.mkdirSync(path.join(w.ws,"memory/swarm"),{recursive:true});w.name("node-a");
      const answer=path.join(w.ws,ANSWER_FILE);fs.renameSync(answer,`${answer}.new`);fs.renameSync(`${answer}.new`,answer);
      await resident.tick();assert.equal(ready,1);
    }finally{await resident.stop();w.close();}
  });
}

test("a clock refusal is one visible local problem until it clears", {timeout:1500},async()=>{
  const w=roleWorld();const warnings:string[]=[];let refused=true;
  let problem="test decider environment differs from .env";
  const clock:ClockSource=async()=>refused?{nowMs:0,bootId:null,settingsOk:false,problem}:w.clock();
  const resident=new RoleResident(w.ws,{primary:async()=>w.start("primary"),receiveOnly:async()=>null,linked:()=>true,log:line=>warnings.push(line)},clock,w.timers,w.wall);
  const file=path.join(w.ws,"memory/swarm/whatsapp-role-problem.json");
  try {
    await resident.tick();const first=fs.readFileSync(file,"utf8");await w.advance(10);await resident.tick();
    assert.equal(fs.readFileSync(file,"utf8"),first,"unchanged refusal does not rewrite its state");
    assert.equal(warnings.filter(line=>line.includes("the bot cannot read its role:")).length,1);
    assert.match(JSON.parse(first).line,/test decider environment differs from .env; restart the bot$/);
    assert.equal(fs.statSync(file).mode&0o777,0o600);
    problem="clock subprocess exceeded its 5 s timeout";
    await resident.tick();
    assert.equal(JSON.parse(fs.readFileSync(file,"utf8")).at_wall,JSON.parse(first).at_wall,
      "a different diagnosis during the same failure keeps its notice key");
    refused=false;w.name("node-a");await resident.tick();await resident.tick();
    assert.equal(warnings.filter(line=>line==="the bot can read its role again").length,1);
    assert.equal(JSON.parse(fs.readFileSync(file,"utf8")).cause,null);
    assert.equal(resident.mode,"primary");
  }finally{await resident.stop();w.close();}
});


for (const countsSleep of [true, false]) {
test(`a short suspend with scheduler counting sleep=${countsSleep} preserves the primary connection`, async()=>{
  const w=roleWorld();w.name("node-a");
  const resident=new RoleResident(w.ws,{
    primary:async()=>w.start("primary"),receiveOnly:async()=>null,linked:()=>true,
  },w.clock,w.timers,w.wall);
  try {
    await resident.tick();
    await w.advance(14_000, countsSleep ? 0 : 13_000);
    await new Promise(resolve=>setImmediate(resolve));
    assert.equal(resident.mode,"primary");
    assert.deepEqual(w.events,["connect:primary"]);
    await w.advance(61_000, countsSleep ? 0 : 60_000);
    await new Promise(resolve=>setImmediate(resolve));
    assert.equal(resident.mode,"disconnected");
  } finally {await resident.stop();w.close();}
});
}


test("an expired transport blocks an outstanding frame while the wake refresh hangs", async () => {
  const w = roleWorld(); w.name("node-a");
  let hang = false;
  let socketOpen = false;
  let frames = 0;
  const resident = new RoleResident(w.ws, {
    primary: async () => {
      socketOpen = true;
      return { alive: () => socketOpen, end: async () => { socketOpen = false; } };
    },
    receiveOnly: async () => null,
    linked: () => true,
  }, () => hang ? new Promise(() => {}) : w.clock(), w.timers, w.wall);
  try {
    await resident.tick();
    const stream = { write: () => { if (socketOpen) frames++; return true; } };
    let resumeSend!: () => void;
    const admitted = new Promise<void>(resolve => { resumeSend = resolve; }).then(() => stream.write());
    const socket = { send: () => {}, _socket: stream };
    guardTransport({ ws: { socket } } as unknown as WASocket, () => resident.allowsTransport());
    hang = true;
    void resident.tick();
    await w.advance(180_000, 179_990);
    resumeSend();
    assert.equal(await admitted, false);
    assert.equal(frames, 0);
    assert.equal(resident.mode, "disconnected");
    assert.equal(socketOpen, false);
  } finally { await resident.stop(); w.close(); }
});
