import {test} from "node:test";
import net from "node:net";
import { BufferJSON, initAuthCreds } from "@whiskeysockets/baileys";
import assert from "node:assert/strict";
import {EventEmitter} from "node:events";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import pino from "pino";
import type {WASocket} from "@whiskeysockets/baileys";
import {openSocket,receiveOnlyDevice,disconnectSocket,socketWindow,sendPresence,reuploadMedia,leaveGroup,PRESENCE_MAX_MS,REUPLOAD_MAX_MS,LEAVE_MAX_MS,type SocketTiming,type SocketOptions} from "./wa_socket.js";
import {ANSWER_FILE,PROMISE_FILE,OUTAGE_FILE,type Decision} from "./swarm_gate.js";
import {deviceDirectory,tryDeviceGuard} from "./device_guard.js";

class Clock implements SocketTiming {
  time=0;tasks=new Set<{at:number,run:()=>void}>();now=()=>this.time;
  after(ms:number,run:()=>void){const task={at:this.time+ms,run};this.tasks.add(task);return()=>{this.tasks.delete(task);};}
  advance(ms:number){this.time+=ms;for(const task of [...this.tasks])if(task.at<=this.time){this.tasks.delete(task);task.run();}}
}
function fakeSocket(){
  const events=new EventEmitter() as EventEmitter&{destroy():void};events.destroy=()=>events.removeAllListeners();
  const ws=Object.assign(new EventEmitter(),{isClosed:false,socket:{terminate(){order.push("terminate");ws.isClosed=true;finish?.();}}});
  const order:string[]=[];let finish:(()=>void)|undefined;
  const raw={ev:events,ws,end(){order.push("end");return new Promise<void>(resolve=>{finish=resolve;});}};
  return {raw,sock:raw as unknown as WASocket,events,ws,order};
}
const options={logger:pino({level:"silent"})} as unknown as SocketOptions;
function grant(release:()=>void,deadlineMs:number|null=100):Decision{return {granted:true,deadlineMs,maxMs:100,release};}

test("a normal connection takes its permit before construction and releases it on open",{timeout:5000},async()=>{
  const clock=new Clock(),socket=fakeSocket();let made=0,released=0;
  const runtime={timing:clock,createPrimary:()=>{made++;return socket.sock;}};
  await assert.rejects(openSocket(options,async()=>({granted:false,refusal:"not-primary",text:"worker"} as unknown as Decision),100,runtime),/worker/);
  assert.equal(made,0);
  await openSocket(options,async()=>grant(()=>released++),100,runtime);assert.equal(made,1);assert.equal(released,0);
  socket.events.emit("connection.update",{connection:"open"});assert.equal(released,1);
  clock.advance(100);assert.deepEqual(socket.order,[]);await disconnectSocket(socket.sock);
  assert.deepEqual(socket.order,["end","terminate"]);
});
test("each auxiliary send closes its transport before releasing a missed permit", { timeout: 5000 }, async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const cases = [
    ["sendPresenceUpdate", PRESENCE_MAX_MS, (sock: WASocket, gate: Parameters<typeof sendPresence>[1]) =>
      sendPresence(sock, gate, "composing", "chat")],
    ["updateMediaMessage", REUPLOAD_MAX_MS, (sock: WASocket, gate: Parameters<typeof sendPresence>[1]) =>
      reuploadMedia(sock, gate, { key: {} })],
    ["groupLeave", LEAVE_MAX_MS, (sock: WASocket, gate: Parameters<typeof sendPresence>[1]) =>
      leaveGroup(sock, gate, "chat")],
  ] as const;
  for (const [method, limit, run] of cases) {
    const socket = fakeSocket();
    let finish: () => void = () => assert.fail("the send never started");
    let sent = false;
    const mocked = { ...socket.raw, [method]: () => new Promise<void>((resolve) => {
      finish = () => { sent = !socket.ws.isClosed; resolve(); };
    }) } as unknown as WASocket;
    const outcome = run(mocked, async () => ({
      granted: true, deadlineMs: limit, maxMs: limit,
      release: () => socket.order.push("release"),
    })).catch(() => undefined);
    await Promise.resolve();
    t.mock.timers.tick(limit);
    await outcome;
    finish();
    assert.deepEqual(socket.order, ["end", "terminate", "release"], method);
    assert.equal(sent, false, method);
  }
});

test("the handshake expires locally without waiting for a peer, and an elapsed permit creates nothing",{timeout:5000},async()=>{
  const clock=new Clock(),socket=fakeSocket();let released=0,made=0;
  const runtime={timing:clock,createPrimary:()=>{made++;return socket.sock;}};
  await openSocket(options,async()=>grant(()=>released++),100,runtime);
  clock.advance(99);assert.deepEqual(socket.order,[]);clock.advance(1);await Promise.resolve();
  assert.deepEqual(socket.order,["end","terminate"]);assert.equal(released,1);
  await assert.rejects(openSocket(options,async()=>{clock.advance(101);return grant(()=>released++);},100,runtime),/expired before opening/);
  assert.equal(made,1);assert.equal(released,2);
});
test("swarm off preserves the unbounded handshake, while the manual linking window is bounded",{timeout:5000},async()=>{
  const clock=new Clock(),socket=fakeSocket();let released=0,expired=0;
  await openSocket(options,async()=>grant(()=>released++,null),100,{timing:clock,createPrimary:()=>socket.sock});
  assert.equal(released,1);assert.equal(clock.tasks.size,0);
  const cancel=socketWindow(120_000,()=>expired++,clock);clock.advance(119_999);assert.equal(expired,0);clock.advance(1);assert.equal(expired,1);cancel();
  const cancelled=socketWindow(120_000,()=>expired++,clock);cancelled();clock.advance(120_000);assert.equal(expired,1);
  await disconnectSocket(socket.sock);
});
function worker(){
  const cases=JSON.parse(fs.readFileSync(path.resolve(import.meta.dirname,"../../../core/fixtures/swarm-permit-cases.json"),"utf8")).cases;
  const c=cases.find((x:{name:string})=>x.name==="an answer that names another node");assert.ok(c);
  const root=fs.mkdtempSync(path.join(os.tmpdir(),"wa-weekly-wrapper-")),s=c.settings;
  fs.writeFileSync(path.join(root,"nucleus.toml"),`[swarm]\nenabled=true\ndecider_key="${s.decider_key}"\nsend_margin="${s.send_margin}"\nact_max="${s.act_max}"\npromise_for="${s.promise_for}"\npromise_grace="${s.promise_grace}"\nwhatsapp_keepalive_for="1s"\n[nodes]\nname="${s.node}"\n[instance]\ntest=true\n`);
  fs.mkdirSync(path.join(root,"memory/swarm"),{recursive:true});
  for(const [name,value]of [[ANSWER_FILE,c.files.answer],[PROMISE_FILE,c.files.promise],[OUTAGE_FILE,c.files.outage]])if(value!==null)fs.writeFileSync(path.join(root,name),value);
  fs.mkdirSync(deviceDirectory(root),{recursive:true});fs.writeFileSync(path.join(deviceDirectory(root),"creds.json"),JSON.stringify({registered:true,me:{id:"fixture"}}));
  return {root,clock:async()=>({nowMs:c.clock.now_ms,bootId:c.clock.boot_id}),close:()=>fs.rmSync(root,{recursive:true,force:true})};
}
test("the actual receive-only wrapper disables protocol callbacks and all app handlers, takes no permit, and closes at its bound",{timeout:5000},async()=>{
  const f=worker(),clock=new Clock(),socket=fakeSocket();let calls=0,created=0;let state:SocketOptions|undefined;
  socket.ws.on("CB:message",()=>calls++);socket.ws.on("CB:receipt",()=>calls++);socket.ws.on("CB:success",()=>calls++);socket.events.on("creds.update",()=>calls++);
  try {
    const run=await receiveOnlyDevice(f.root,f.clock,options,async()=>[2,0,0],{timing:clock,createReceiveOnly:config=>{created++;state=config;return socket.sock as never;}});
    assert.ok(run);assert.equal(created,1);assert.equal("send" in run,false);assert.equal("sock" in run,false);
    socket.ws.emit("CB:message");socket.ws.emit("CB:receipt");socket.ws.emit("CB:success");socket.events.emit("creds.update",{});assert.equal(calls,0);
    assert.equal(await run.authenticated, true);
    assert.equal(fs.existsSync(path.join(f.root,"memory/swarm/long-acts")),false);
    await state!.auth!.keys.set({"fixture":{test:Buffer.from("not stored")}} as never);
    assert.equal(fs.existsSync(path.join(deviceDirectory(f.root),"fixture-test.json")),false);
    clock.advance(999);assert.equal(run.alive(),true);clock.advance(1);await Promise.resolve();await run.end();
    assert.deepEqual(socket.order,["end","terminate"]);assert.equal(run.alive(),false);
    const owner=tryDeviceGuard(f.root,"device");assert.ok(owner);owner.release();
  }finally{f.close();}
});
test("a slow auth/version setup never constructs a worker socket after its connection window",{timeout:5000},async()=>{
  const f=worker(),clock=new Clock();let made=0;
  try {
    const run=await receiveOnlyDevice(f.root,f.clock,options,async()=>{clock.advance(1000);return [2,0,0];},{timing:clock,createReceiveOnly:()=>{made++;throw Error("late construction");}});
    assert.equal(run,null);assert.equal(made,0);const owner=tryDeviceGuard(f.root,"device");assert.ok(owner);owner.release();
  }finally{f.close();}
});

test("a never-answering version lookup releases the worker role watcher at the same bounded deadline",{timeout:5000},async()=>{
  const f=worker(),clock=new Clock();let entered!:()=>void;const ready=new Promise<void>(resolve=>{entered=resolve;});
  try {
    const pending=receiveOnlyDevice(f.root,f.clock,options,()=>{entered();return new Promise(()=>{});},{timing:clock,createReceiveOnly:()=>{throw Error("must never connect");}});
    await ready;clock.advance(1000);assert.equal(await pending,null);
    const owner=tryDeviceGuard(f.root,"device");assert.ok(owner);owner.release();
  }finally{f.close();}
});

test("the actual lower-level worker socket connects only to its local test endpoint", {timeout:5000}, async () => {
  const f = worker();
  const credentials = { ...initAuthCreds(), registered: true, me: { id: ["1", "s.whatsapp.net"].join("@") } };
  fs.writeFileSync(path.join(deviceDirectory(f.root), "creds.json"), JSON.stringify(credentials, BufferJSON.replacer));
  let contacted!: () => void;
  const connection = new Promise<void>(resolve => { contacted = resolve; });
  const server = net.createServer(socket => {
    socket.destroy();
    contacted();
  });
  await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
  try {
    const address = server.address();
    assert.ok(address && typeof address !== "string");
    const run = await receiveOnlyDevice(f.root, f.clock, {
      ...options, waWebSocketUrl: `ws://127.0.0.1:${address.port}/`,
    }, async () => [2, 0, 0]);
    assert.ok(run);
    await connection;
    await run.end();
    assert.equal(await run.authenticated, false);
  } finally {
    await new Promise<void>((resolve, reject) => server.close(error => error ? reject(error) : resolve()));
    f.close();
  }
});
