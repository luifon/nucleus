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

function roleWorld() {
  const ws=fs.mkdtempSync(path.join(os.tmpdir(),"wa-resident-"));
  const keys=generateKeyPairSync("ed25519");const pub=(keys.publicKey.export({type:"spki",format:"der"}) as Buffer).subarray(-32).toString("base64");
  fs.mkdirSync(path.join(ws,"memory/swarm"),{recursive:true});
  fs.writeFileSync(path.join(ws,"nucleus.toml"),`[swarm]\nenabled=true\ndecider_key="${pub}"\nsend_margin="1s"\nact_max="5s"\nreport_every="1s"\nrequest_timeout="1s"\nrole_watch_every="1s"\nwhatsapp_keepalive_every="4s"\nwhatsapp_keepalive_for="1s"\n[nodes]\nname="node-a"\n[instance]\ntest=true\n`);
  let boot=1_000_000,wall=1_000_000,calls=0,next=0;const timeouts=new Map<number,{at:number,run:()=>void}>();
  const timers:RoleScheduler={now:()=>boot,after:(ms,run)=>{const id=++next;timeouts.set(id,{at:boot+ms,run});return()=>{timeouts.delete(id);};},repeat:()=>()=>{}};
  const clock:ClockSource=async()=>{calls++;return {nowMs:boot,bootId:"s9-boot",settingsOk:true};};
  function name(primary:string|null,validity=60_000) {
    const answer=JSON.stringify({to:"node-a",seq:1,instance_kind:"test",primary,term:1,validity_ms:validity,list_version:"s9",nodes:[],as_of_wall:wall});
    const sig=sign(null,Buffer.from(`nucleus-swarm-answer-test-v1\n${answer}`),keys.privateKey).toString("base64");
    fs.writeFileSync(path.join(ws,ANSWER_FILE),JSON.stringify({format:1,answer:{body:answer,sig},sent_at_boot_ms:boot,boot_id:"s9-boot",highest_term:1,sent_at_wall:wall,received_at_wall:wall}));
  }
  async function advance(ms:number) {boot+=ms;wall+=ms;for(const [id,item] of [...timeouts])if(item.at<=boot){timeouts.delete(id);item.run();}await Promise.resolve();await Promise.resolve();}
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
