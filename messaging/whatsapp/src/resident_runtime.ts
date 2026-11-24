// S7's resident pattern: wait before opening shared stores, then exit on
// demotion. The existing keep-alive job starts a fresh standby process;
// every promotion therefore opens the current replica files afresh.
import pino from "pino";
import { RoleResident } from "./swarm_role.js";
import { binaryClock } from "./swarm_gate.js";
import { linkedDevice, type DeviceGuard } from "./device_guard.js";
import { receiveOnlyDevice } from "./wa_socket.js";
import { resolveWaVersion, waVersionCachePath } from "./wa_version.js";
import { exitCleanlyOnStop, type StopLog } from "./stop.js";
import type { FakeTransport } from "./fake_transport.js";
import type { Config } from "./config.js";

export async function waitForPrimary(config:Config,owner:DeviceGuard,log:StopLog,stop:()=>Promise<void>,fake:FakeTransport|null=null):Promise<RoleResident> {
  const ws=config.workspaceRoot;const clock=binaryClock(config.nucleusBin??"nucleus",ws);
  let ready!:()=>void;let stopping=false;
  const firstPrimary=new Promise<void>(resolve=>{ready=resolve;});
  const resident=new RoleResident(ws,{
    primary:async()=>({alive:()=>!stopping,end:async()=>{if(stopping)return;stopping=true;await stop();}}),
    ready,
    linked:()=>config.testInstance||linkedDevice(ws),
    receiveOnly:()=>fake?Promise.resolve(fake.receiveOnly()):config.testInstance?Promise.resolve(null):receiveOnlyDevice(ws,clock,{logger:pino({level:"silent"})},
      async()=> (await resolveWaVersion({cachePath:waVersionCachePath(ws),maxAgeMs:config.link.waVersionMaxAgeMs})).version),
    log:message=>log.warn({},`whatsapp: ${message}`),
  },clock);
  exitCleanlyOnStop(async()=>{try{await resident.stop();}finally{owner.release();}},log,resident.settings.whatsappStopTimeoutMs);
  process.once("exit",()=>owner.release());
  log.warn({},"whatsapp: waiting for primary role before opening shared stores");
  resident.start();await firstPrimary;return resident;
}
