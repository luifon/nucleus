import {test} from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import {spawn} from "node:child_process";
import {pathToFileURL} from "node:url";
import {tryDeviceGuard,linkedDevice,deviceDirectory,markDeviceUnlinked,clearDeviceUnlinked} from "./device_guard.js";
import {withTimeout} from "./outbound_drain.js";

test("one bot and one connection owner per machine, with immediate release",{timeout:5000},()=>{
  const root=fs.mkdtempSync(path.join(os.tmpdir(),"wa-owner-"));
  try {
    const bot=tryDeviceGuard(root,"bot")!;assert.ok(bot);assert.equal(tryDeviceGuard(root,"bot"),null);
    const device=tryDeviceGuard(root,"device")!;assert.ok(device);assert.equal(tryDeviceGuard(root,"device"),null);
    device.release();bot.release();
    const next=tryDeviceGuard(root,"device");assert.ok(next);next.release();
    assert.equal(linkedDevice(root),false);fs.writeFileSync(path.join(deviceDirectory(root),"creds.json"),JSON.stringify({registered:true,me:{id:"fixture-device"}}));assert.equal(linkedDevice(root),true);
    markDeviceUnlinked(root);assert.equal(linkedDevice(root),false);clearDeviceUnlinked(root);assert.equal(linkedDevice(root),true);
  }finally{fs.rmSync(root,{recursive:true,force:true});}
});

// The TS loader took over three seconds to start under the Linux suite.
// Keep the existing startup budget elsewhere and the same lock assertions.
const startupTimeout = process.platform === "linux" ? 20_000 : 3_000;
const fixtureTimeout = process.platform === "linux" ? 30_000 : 8_000;

test("process death releases device ownership without a stale-PID exception",{timeout:fixtureTimeout},async()=>{
  const root=fs.mkdtempSync(path.join(os.tmpdir(),"wa-owner-crash-"));
  const loader=pathToFileURL(path.resolve(import.meta.dirname,"../node_modules/tsx/dist/loader.mjs")).href;
  const module=pathToFileURL(path.join(import.meta.dirname,"device_guard.ts")).href;
  // The fixture keeps its guard reachable from an exit handler, as the bot
  // does (index.ts): a guard nothing refers to can be collected, and the
  // collection closes its SQLite handle and releases the lock while the
  // process still runs (seen once in a full suite run on macOS).
  const code=`import {tryDeviceGuard} from ${JSON.stringify(module)}; const guard=tryDeviceGuard(process.env.FIXTURE_ROOT,'device'); if(!guard)process.exit(2); process.once('exit',()=>guard.release()); setTimeout(()=>{globalThis.gc?.(); console.log('owned');},50); setInterval(()=>{},1000);`;
  const child=spawn(process.execPath,["--expose-gc","--import",loader,"--input-type=module","-e",code],{env:{...process.env,FIXTURE_ROOT:root},stdio:["ignore","pipe","pipe"]});
  const exited=new Promise<void>(resolve=>{child.once("exit",()=>resolve());child.once("error",()=>resolve());});
  try {
    await withTimeout(new Promise<void>((resolve,reject)=>{child.stdout.once("data",()=>resolve());child.once("error",reject);child.once("exit",()=>reject(Error("guard fixture exited before readiness")));}),startupTimeout);
    assert.equal(tryDeviceGuard(root,"device"),null);child.kill("SIGKILL");await withTimeout(exited,3000);
    const next=tryDeviceGuard(root,"device");assert.ok(next);next.release();
  }finally{child.kill("SIGKILL");await withTimeout(exited,3000).catch(()=>{});fs.rmSync(root,{recursive:true,force:true});}
});
