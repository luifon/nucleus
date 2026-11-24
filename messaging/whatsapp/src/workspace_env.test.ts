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
