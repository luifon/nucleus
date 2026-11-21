// This test is also launched by Rust's real test-decider/proxy fixture.
// Without that private fixture it is explicitly skipped, never simulated
// with invented answers and never replaced by a real WhatsApp connection.
import {test} from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import {DatabaseSync} from "node:sqlite";
import type {WAMessage} from "@whiskeysockets/baileys";
import {RoleResident,type RoleScheduler,type DeviceRun} from "./swarm_role.js";
import {FakeTransport} from "./fake_transport.js";
import {ChatSessionStore,OutboundQueueStore} from "./db.js";
import {TurnStore,InboundGate} from "./turn_store.js";
import {SentMessageStore} from "./sent_store.js";
import {IncomingBatches,backlogAdmitted} from "./backlog.js";
import {OutboundDrain} from "./outbound_drain.js";
import {GroupAllowlist,resolveTarget,type TargetConfig} from "./target_policy.js";
import {permit,ANSWER_FILE,type ClockSource} from "./swarm_gate.js";
import * as wa from "./wa_socket.js";
import {outboundFilePath,type FileLine} from "./file_transport.js";

interface Frame {name:string;primary:string;at_ms:number;now_ms:number;wall_ms:number;boot_id:string;answers:unknown[];clone:[number,number]|null}
interface Scenario {format:1;nodes:[string,string];frames:Frame[];initial_wall_ms:number}
const scenarioPath=process.env.NUCLEUS_S9_SCENARIO;
const CHAT=["fixture-group","g.us"].join("@");
const settle=()=>new Promise<void>(resolve=>setImmediate(resolve));
class Timeline implements RoleScheduler {
  boot:number;wall:number;private serial=0;
  private tasks=new Map<number,{at:number,repeat:number|null,run:()=>void}>();
  constructor(frame:Frame){this.boot=frame.now_ms;this.wall=frame.wall_ms;}
  now=()=>this.boot;
  after(ms:number,run:()=>void):()=>void {const id=++this.serial;this.tasks.set(id,{at:this.boot+ms,repeat:null,run});return()=>{this.tasks.delete(id);};}
  repeat(ms:number,run:()=>void):()=>void {const id=++this.serial;this.tasks.set(id,{at:this.boot+ms,repeat:ms,run});return()=>{this.tasks.delete(id);};}
  async advance(frame:Frame):Promise<void> {
    const start=this.boot,wall=this.wall;
    while(true){
      const next=[...this.tasks.entries()].sort((a,b)=>a[1].at-b[1].at||a[0]-b[0])[0];
      if(!next||next[1].at>frame.now_ms)break;
      this.boot=next[1].at;this.wall=wall+(this.boot-start);
      const [id,task]=next;if(task.repeat===null)this.tasks.delete(id);else task.at+=task.repeat;
      task.run();await settle();
    }
    this.boot=frame.now_ms;this.wall=frame.wall_ms;await settle();
  }
}
const msg=(id:string,seconds:number|undefined,chat=CHAT):WAMessage=>({key:{id,remoteJid:chat,fromMe:false},messageTimestamp:seconds,message:{conversation:id}} as WAMessage);

async function runScenario(file:string):Promise<void> {
  const scenario=JSON.parse(fs.readFileSync(file,"utf8")) as Scenario;assert.equal(scenario.format,1);
  const time=new Timeline(scenario.frames[0]);const initial=scenario.initial_wall_ms;
  const events=(node:number)=>{
    const common=[
      {at_ms:0,type:"batch",batch_type:"notify",messages:[msg("live-a",initial/1000)]},
      {at_ms:1000,type:"batch",batch_type:"notify",messages:[msg("uncloned",(initial+1000)/1000)]},
      {at_ms:1000,type:"server-ack",id:"prior-server-ack"},
      {at_ms:11000,type:"batch",batch_type:"notify",messages:[msg("weekly-a",(initial+11000)/1000)]},
    ];
    if(node===1)common.push({at_ms:10000,type:"batch",batch_type:"append",messages:[msg("b-only",(initial+10000)/1000),msg("old",(initial+10000-86_401_000)/1000),msg("edge",(initial+10000-86_400_000)/1000),msg("already-sent",(initial+10000)/1000),msg("undated",undefined),msg("not-allowed",(initial+10000)/1000,"unconfigured-chat")]});
    if(node===0)common.push({at_ms:21000,type:"batch",batch_type:"append",messages:[msg("a-return",(initial+21000)/1000),msg("b-only",(initial+10000)/1000),msg("old",(initial+10000-86_401_000)/1000)]});
    return common.sort((a,b)=>a.at_ms-b.at_ms);
  };
  const config:TargetConfig={allowedDmSenders:new Set(),allowedChatIds:[CHAT],brainDumpChatIds:[],allowedGroupNames:[],brainDumpGroupNames:[]};
  const groups=new GroupAllowlist(config);const handedOff:Array<{node:number,id:string}>=[];const pending:Promise<void>[]=[];
  interface Stores {sessions:ChatSessionStore;outbox:OutboundQueueStore;turns:TurnStore;sent:SentMessageStore;drain:OutboundDrain;incoming:IncomingBatches}
  const active:Array<Stores|null>=[null,null];const seeded=[false,false];let response=0;
  const devices=scenario.nodes.map((ws,index)=>{
    const script=path.join(ws,"device-script.json");fs.writeFileSync(script,JSON.stringify({format:1,events:events(index)}));
    return new FakeTransport(ws,script);
  });
  const dbPaths=scenario.nodes.map(ws=>{const dir=path.join(ws,"app");fs.mkdirSync(dir,{recursive:true});return path.join(dir,"whatsapp.db");});
  // The application databases are private owner fixtures: role safety uses
  // the real signed-answer gate with its injected boot clock, not a build
  // feature that lets a production database ignore the role.
  const clocks:ClockSource[]=scenario.nodes.map(()=>async()=>({nowMs:time.boot,bootId:scenario.frames[0].boot_id,settingsOk:true}));
  const assertConnections=()=>assert.ok(devices.filter(device=>device.mode==="primary").length<=1,"two normal devices must never be connected");
  const open=async(index:number):Promise<DeviceRun>=>{
    assert.equal(active[index],null);const ws=scenario.nodes[index];
    const sessions=new ChatSessionStore(dbPaths[index]),outbox=new OutboundQueueStore(dbPaths[index]),turns=new TurnStore(dbPaths[index]),sent=new SentMessageStore(dbPaths[index]);
    const inbound=new InboundGate(turns);const fake=devices[index];
    if(index===0&&!seeded[index]){
      seeded[index]=true;const outgoing=msg("already-sent",initial/1000);outgoing.key.fromMe=true;sent.record(outgoing);
      const id=outbox.enqueue({target:CHAT,body:"prior delivered response",source:"fixture"});outbox.markInFlight(id,"prior-server-ack");
    }
    const incoming=new IncomingBatches(async message=>{
      if(!await permit(ws,clocks[index],0).then(decision=>{if(!decision.granted)return false;decision.release();return true;}))return;
      if(!resolveTarget(message.key.remoteJid??"",config,groups))return;
      if(!backlogAdmitted(message,turns,sent,86_400_000,message.message?.conversation??"",time.wall))return;
      const id=message.key.id!;const gate=inbound.begin(CHAT,id);if(!gate.handle)return;
      handedOff.push({node:index,id});outbox.enqueue({target:CHAT,body:`reply:${id}`,source:"chat:reply",dedupKey:`fixture-reply:${id}`});inbound.end(CHAT,id,true);
    });
    const drain=new OutboundDrain({store:outbox,resolveTarget:target=>resolveTarget(target,config,groups),send:fake.send,newMessageId:()=>`response-${index}-${++response}`,
      gate:(max,key)=>permit(ws,clocks[index],max,key),rules:()=>({credentials:[],identifiers:[],words:[]}),withheldNote:"withheld",mediaMaxBytes:1_000_000,
      log:{info(){},warn(){},error(){}},fatal:async message=>assert.fail(message),timeoutFor:()=>100,fileMode:true});
    const sock=fake.connect();assertConnections();
    wa.onEvent(sock,"messages.upsert",batch=>{pending.push(incoming.push(batch.type,batch.messages));});
    wa.onEvent(sock,"messages.update",updates=>{for(const update of updates)if(update.key.id&&(update.update.status??0)>=2)drain.onServerAck(update.key.id);});
    wa.onEvent(sock,"connection.update",update=>{if(update.connection==="open"){incoming.opened();drain.linkUp();}else if(update.connection==="close"){incoming.closed();drain.linkDown();}});
    active[index]={sessions,outbox,turns,sent,drain,incoming};let running=true;
    return {alive:()=>running,end:async()=>{if(!running)return;running=false;incoming.closed();await wa.endSocket(sock);outbox.close();turns.close();sent.close();sessions.close();active[index]=null;}};
  };
  const residents=scenario.nodes.map((ws,index)=>new RoleResident(ws,{primary:()=>open(index),receiveOnly:async()=>{const running=devices[index].receiveOnly();assertConnections();return running;},linked:()=>true},clocks[index],time,()=>time.wall));
  const flush=async()=>{
    await settle();while(pending.length)await Promise.all(pending.splice(0));
    for(const stores of active)if(stores)await stores.drain.tick();await settle();
  };
  async function clone(from:number,to:number){
    assert.equal(active[to],null,"a replica must not be opened by a standby runtime");await flush();
    const raw=new DatabaseSync(dbPaths[from],{readOnly:true});const tmp=`${dbPaths[to]}.snapshot`;
    try{raw.prepare("VACUUM INTO ?").run(tmp);}finally{raw.close();}
    fs.renameSync(tmp,dbPaths[to]);
  }
  try {
    let started=false;
    for(const frame of scenario.frames){
      await time.advance(frame);
      for(const [index,ws] of scenario.nodes.entries())fs.writeFileSync(path.join(ws,ANSWER_FILE),JSON.stringify(frame.answers[index]));
      // Queue this frame's deliveries before a newly promoted device opens,
      // so separate offline batches share the actual oldest-first queue.
      for(const device of devices)device.advance(frame.at_ms);
      for(const resident of residents)await resident.tick();
      if(!started){for(const resident of residents)resident.start();started=true;}
      await flush();assertConnections();
      const selected=scenario.nodes.findIndex(ws=>path.basename(ws)===frame.primary);
      assert.equal(devices[selected].mode,"primary",`${frame.name}: the decider's primary connects`);
      if(frame.clone)await clone(...frame.clone);
    }
    const lines=devices.map(device=>{const file=outboundFilePath(device.workspaceRoot);return fs.existsSync(file)?fs.readFileSync(file,"utf8").trim().split("\n").filter(Boolean).map(line=>JSON.parse(line) as FileLine):[];});
    assert.deepEqual(lines[0].map(line=>line.body),["reply:live-a","reply:uncloned","reply:a-return"]);
    assert.deepEqual(lines[1].map(line=>line.body),["reply:edge","reply:uncloned","reply:b-only","reply:weekly-a"]);
    for(const id of ["live-a","edge","b-only","weekly-a","a-return"])assert.equal(handedOff.filter(item=>item.id===id).length,1,`${id} starts one turn`);
    assert.equal(handedOff.filter(item=>item.id==="uncloned").length,2,"one accepted duplicate: the first completed hand-off was not cloned");
    for(const id of ["old","undated","already-sent","not-allowed"])assert.equal(handedOff.filter(item=>item.id===id).length,0,`${id} starts no turn`);
    for(const device of devices){
      const weekly=device.observations.filter(event=>event.mode==="receive-only");assert.ok(weekly.length>0);
      assert.ok(weekly.every(event=>event.kind==="connect"||event.kind==="disconnect"),"weekly devices store/ack/read/send/presence nothing");
    }
    const final=active[0]!;assert.equal(final.outbox.status(1),"sent","the local-file server acknowledgement survives both clones");
    const raw=new DatabaseSync(dbPaths[0],{readOnly:true});const old=raw.prepare("SELECT COUNT(*) AS n FROM whatsapp_backlog").get()?.n;raw.close();assert.equal(old,2);
    const result={switches:["node-a","node-b","node-a"],reply_lines:lines.flat().length,accepted_uncloned_duplicates:1,stale_records:old,weekly_application_calls:0,server_ack_recorded:true};
    fs.writeFileSync(path.join(path.dirname(file),"result.json"),JSON.stringify(result));console.log(`S9 scenario verified: ${JSON.stringify(result)}`);
  }finally{for(const resident of residents)await resident.stop();for(const device of devices)await device.stop();}
}

test("S9: both primary switches, cloned records, accepted duplicate, old backlog, acknowledgements and silent weekly devices",{skip:!scenarioPath,timeout:30000},async()=>{await runScenario(scenarioPath!);});
