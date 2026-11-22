import { test, expect } from "vitest";
import fs from "node:fs";
import vm from "node:vm";

function worker(payload: string) {
  const events: Record<string,(e:unknown)=>void>={}; const notices:unknown[]=[];
  const self={location:{origin:"https://alternate.example.test"},addEventListener:(kind:string,f:(e:unknown)=>void)=>{events[kind]=f;},registration:{showNotification:(title:string,options:unknown)=>{notices.push({title,options});return Promise.resolve();}}};
  vm.runInNewContext(fs.readFileSync(new URL("../../public/swarm-push-worker.js",import.meta.url),"utf8"),{self,URL});
  events.push({data:{text:()=>payload},waitUntil:()=>{}});
  return notices;
}
test("F12 push opens this dashboard origin without depending on a node supplied URL",()=>{
  const text="Nucleus: the decider receives no report from any node. If Nucleus still answers on WhatsApp, a node is serving and only the decider connection is affected. Open this dashboard to check the nodes.";
  const notices=worker(text) as {options:{body:string,data:{url:string}}}[];
  expect(notices).toHaveLength(1);
  expect(notices[0].options.data.url).toBe("https://alternate.example.test/swarm");
});
test("F4 the public push authority cannot choose the browser click address",()=>{
  const notices=worker("Nucleus arbitrary server text https://outside.example.test/swarm") as {options:{data:{url:string}}}[];
  expect(notices).toHaveLength(1);
  expect(notices[0].options.data.url).toBe("https://alternate.example.test/swarm");
  expect(worker("Nucleus "+"x".repeat(1001))).toHaveLength(0);
});
