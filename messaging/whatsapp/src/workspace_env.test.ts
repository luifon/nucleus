import {test} from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import {importWorkspaceEnv,workspaceChildEnv} from "./workspace_env.js";
import {binaryClock} from "./swarm_gate.js";

test("clock policy reloads dotenv instead of inheriting the bot's stale decider URL",async()=>{
  const ws=fs.mkdtempSync(path.join(os.tmpdir(),"wa-clock-env-"));
  const key="NUCLEUS_DECIDER_URL",prior=process.env[key];delete process.env[key];
  try {
    const old="http://127.0.0.1:17001",current="http://127.0.0.1:17002";
    fs.writeFileSync(path.join(ws,".env"),old);
    importWorkspaceEnv(ws,key,old);
    // A local clock stand-in implements the same inherited-vs-file guard
    // as the Rust test-instance loader, without a build or network access.
    const bin=path.join(ws,"clock");
    fs.writeFileSync(bin,`#!${process.execPath}\nconst fs=require('node:fs');const expected=fs.readFileSync(${JSON.stringify(path.join(ws,".env"))},'utf8');console.log(JSON.stringify({now_ms:1,boot_id:'test-boot',settings_ok:!process.env.NUCLEUS_DECIDER_URL||process.env.NUCLEUS_DECIDER_URL===expected}));\n`,{mode:0o755});
    const clock=binaryClock(bin,ws);
    assert.equal((await clock()).settingsOk,true);
    fs.writeFileSync(path.join(ws,".env"),current);
    assert.equal((await clock()).settingsOk,true,"a file edit must not turn a loaded value into an explicit conflicting override");
    assert.equal(process.env[key],old,"the bot's own config snapshot stays intact");
    process.env[key]="http://127.0.0.1:17003";
    assert.equal((await clock()).settingsOk,false,"an explicit override must still fail the test-instance guard");
    assert.equal(workspaceChildEnv(path.join(ws,"other"))[key],process.env[key],"another workspace cannot discard launch overrides");
  }finally{
    if(prior===undefined)delete process.env[key];else process.env[key]=prior;
    fs.rmSync(ws,{recursive:true,force:true});
  }
});

test("an explicit launch value is never removed even when it equals dotenv",()=>{
  const key="NUCLEUS_ENV_PROVENANCE_TEST",prior=process.env[key];
  const ws=fs.mkdtempSync(path.join(os.tmpdir(),"wa-env-origin-"));
  try{process.env[key]="explicit";importWorkspaceEnv(ws,key,"explicit");assert.equal(workspaceChildEnv(ws)[key],"explicit");}
  finally{if(prior===undefined)delete process.env[key];else process.env[key]=prior;fs.rmSync(ws,{recursive:true,force:true});}
});


test("dotenv values used by the active bot remain in policy subprocesses",()=>{
  const key="WHATSAPP_ALLOWED_DM_JIDS",prior=process.env[key];delete process.env[key];
  const ws=fs.mkdtempSync(path.join(os.tmpdir(),"wa-env-active-"));
  try{importWorkspaceEnv(ws,key,"fixture");assert.equal(workspaceChildEnv(ws)[key],"fixture");}
  finally{if(prior===undefined)delete process.env[key];else process.env[key]=prior;fs.rmSync(ws,{recursive:true,force:true});}
});

test("clock failures carry a bounded diagnosis instead of becoming silent unknown roles",async()=>{
  const ws=fs.mkdtempSync(path.join(os.tmpdir(),"wa-clock-cause-"));const bin=path.join(ws,"clock");
  const script=(text:string)=>fs.writeFileSync(bin,`#!${process.execPath}\n${text}\n`,{mode:0o755});
  try {
    script(`process.stderr.write('NUCLEUS_DECIDER_URL in the environment differs from this test instance\\'s .env');process.exit(1);`);
    assert.match((await binaryClock(bin,ws)()).problem!,/NUCLEUS_DECIDER_URL.*differs.*\.env/);
    script(`if(process.argv[2]==='instance'){console.log('Node signer    REFUSED    signer socket unavailable');process.exit(1);}console.log(JSON.stringify({now_ms:1,boot_id:'test-boot',settings_ok:false}));`);
    const refused=await binaryClock(bin,ws)();assert.equal(refused.settingsOk,false);assert.match(refused.problem!,/Node signer: signer socket unavailable/);
    script(`console.log('not-json');`);assert.match((await binaryClock(bin,ws)()).problem!,/invalid JSON/);
    script(`console.log('{}');`);assert.match((await binaryClock(bin,ws)()).problem!,/no valid clock or boot identity/);
    assert.match((await binaryClock(path.join(ws,"missing"),ws)()).problem!,/ENOENT/);
  }finally{fs.rmSync(ws,{recursive:true,force:true});}
});

test("later model, sandbox and checked-output policy children use the same fresh environment",async()=>{
  const {realSandboxDeps}=await import("./sandbox.js");
  const {fallbackModel,newWindowArgs}=await import("./claude_session.js");
  const {nucleusActionStores}=await import("./checked_output.js");
  const ws=fs.mkdtempSync(path.join(os.tmpdir(),"wa-policy-env-"));const key="NUCLEUS_DECIDER_URL",prior=process.env[key];delete process.env[key];
  try {
    importWorkspaceEnv(ws,key,"http://127.0.0.1:17001");
    fs.writeFileSync(path.join(ws,"nucleus.toml"),"[swarm]\nenabled=false\n[sandbox]\nenabled=false\n");
    const bin=path.join(ws,"policy");
    fs.writeFileSync(bin,`#!${process.execPath}\nif(process.env.NUCLEUS_DECIDER_URL)process.exit(1);if(process.argv[2]==='models')console.log(JSON.stringify({fallback:'fixture-model'}));else if(process.argv[2]==='actions')console.log(JSON.stringify({findings:[]}));else console.log('sandbox-ok');\n`,{mode:0o755});
    assert.equal(realSandboxDeps.run(bin,[],ws),"sandbox-ok\n");
    assert.equal(fallbackModel(ws,bin),"fixture-model");
    assert.deepEqual(await nucleusActionStores(bin,ws,{warn(){}}).check("reply",0,null),{findings:[]});
    fs.writeFileSync(path.join(ws,"nucleus.toml"),"");
    const opts={workspaceRoot:ws,tmuxSession:"fixture",env:{}};
    assert.match(newWindowArgs(opts,"session",false,"window",undefined,{}).at(-1)!,/env -u NUCLEUS_DECIDER_URL/);
    assert.doesNotMatch(newWindowArgs(opts,"session",false,"window",undefined,{NUCLEUS_DECIDER_URL:"explicit"}).at(-1)!,/env -u NUCLEUS_DECIDER_URL/);
  }finally{if(prior===undefined)delete process.env[key];else process.env[key]=prior;fs.rmSync(ws,{recursive:true,force:true});}
});
