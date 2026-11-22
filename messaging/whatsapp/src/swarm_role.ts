// S9 fills the S7 hook. The answer is read only through the S3 gate;
// a resident on a worker never constructs the bot's shared stores.
import fs from "node:fs";
import path from "node:path";
import { performance } from "node:perf_hooks";
import { binaryClock, connectionRole, permit, readSettings, type ClockSource, type Permit, type SwarmSettings } from "./swarm_gate.js";
import { deviceDirectory } from "./device_guard.js";
import { gateClosed } from "./restore_gate.js";

export async function connectsOnThisNode(ws: string, clock: ClockSource, maxMs=0): Promise<boolean> {
  if(gateClosed(ws)!==null)return false;
  const decision=await permit(ws,clock,maxMs,"wa-connect");
  if(!decision.granted)return false;
  decision.release();return true;
}
export interface DeviceRun {
  alive(): boolean;
  end(): Promise<void>;
  authenticated?: Promise<boolean>;
}
export interface RoleScheduler {
  now():number;
  after(ms:number,run:()=>void):()=>void;
  repeat(ms:number,run:()=>void):()=>void;
}
const realScheduler:RoleScheduler={
  now:()=>performance.now(),
  after:(ms,run)=>{const timer=setTimeout(run,ms);timer.unref();return()=>clearTimeout(timer);},
  repeat:(ms,run)=>{const timer=setInterval(run,ms);return()=>clearInterval(timer);},
};
export interface RoleDevices {
  primary():Promise<DeviceRun|null>;
  receiveOnly():Promise<DeviceRun|null>;
  linked():boolean;
  ready?():void;
  log?(message:string):void;
}
export class RoleResident {
  private primary:DeviceRun|null=null;
  private weekly:DeviceRun|null=null;
  private lease:Permit|null=null;
  private cancelLease:(()=>void)|null=null;
  private cancelWeekly:(()=>void)|null=null;
  private cancelPoll:(()=>void)|null=null;
  private busy=false;
  private stopped=false;
  private generation=0;
  private nextWeekly:number|null=null;
  private readonly scheduleFile:string;
  readonly settings:SwarmSettings;
  constructor(private readonly ws:string,private readonly devices:RoleDevices,
    private readonly clock:ClockSource=binaryClock("nucleus",ws),
    private readonly timers:RoleScheduler=realScheduler,private readonly wallNow:()=>number=Date.now) {
    const settings=readSettings(ws);if(!settings)throw Error("the [swarm] settings cannot be read");this.settings=settings;
    this.scheduleFile=path.join(deviceDirectory(ws),"keepalive.json");
    try{const value=JSON.parse(fs.readFileSync(this.scheduleFile,"utf8"));if(typeof value.at_wall!=="number"||!Number.isFinite(value.at_wall))throw Error("bad schedule");this.nextWeekly=typeof value.next_at_wall==="number"&&Number.isFinite(value.next_at_wall)?value.next_at_wall:value.at_wall+settings.whatsappKeepaliveEveryMs;}
    catch(error){if((error as NodeJS.ErrnoException).code!=="ENOENT"){this.nextWeekly=null;this.devices.log?.("weekly device schedule is unreadable; no recent attempt is known, so a verified worker will try a bounded silent connection");}}
  }
  get mode():"primary"|"receive-only"|"disconnected" {return this.primary?.alive()?"primary":this.weekly?.alive()?"receive-only":"disconnected";}
  start():void {
    if(this.cancelPoll)return;
    const interval=Math.max(1,Math.min(this.settings.roleWatchEveryMs,this.settings.actMaxMs)/2);
    this.cancelPoll=this.timers.repeat(interval,()=>{void this.tick().catch(error=>this.devices.log?.(String(error)));});
    void this.tick().catch(error=>this.devices.log?.(String(error)));
  }
  private clearLease():void {this.cancelLease?.();this.cancelLease=null;this.lease?.release();this.lease=null;}
  private async stopPrimary():Promise<void> {
    this.generation++;this.clearLease();const running=this.primary;this.primary=null;
    if(running)await running.end();
  }
  private async stopWeekly():Promise<void> {
    this.generation++;this.cancelWeekly?.();this.cancelWeekly=null;const running=this.weekly;this.weekly=null;
    if(running)await running.end();
  }
  private rememberWeekly(authenticated: boolean): void {
    const at = this.wallNow();
    const next = at + (authenticated ? this.settings.whatsappKeepaliveEveryMs
      : Math.min(86_400_000, this.settings.whatsappKeepaliveEveryMs / 2));
    fs.mkdirSync(path.dirname(this.scheduleFile), { recursive: true, mode: 0o700 });
    const tmp = `${this.scheduleFile}.tmp`;
    const fd = fs.openSync(tmp, "w", 0o600);
    try {
      fs.writeSync(fd, JSON.stringify({ at_wall: at, next_at_wall: next }));
      fs.fsyncSync(fd);
    } finally {
      fs.closeSync(fd);
    }
    fs.renameSync(tmp, this.scheduleFile);
    this.nextWeekly = next;
  }
  async tick():Promise<void> {
    if(this.busy||this.stopped)return;this.busy=true;
    try {
      const started=this.timers.now();const role=await connectionRole(this.ws,this.clock);
      if(this.stopped)return;
      if(role==="off"||role==="named") {
        const window=Math.min(this.settings.roleWatchEveryMs,this.settings.actMaxMs);
        const next=await permit(this.ws,this.clock,window,null);
        let remaining=window-(this.timers.now()-started);
        if(!next.granted||remaining<=0){if(next.granted)next.release();await this.stopPrimary();await this.stopWeekly();return;}
        await this.stopWeekly();remaining=window-(this.timers.now()-started);
        if(remaining<=0){next.release();await this.stopPrimary();return;}
        this.clearLease();this.lease=next;
        if(next.deadlineMs!==null)this.cancelLease=this.timers.after(remaining,()=>{void this.stopPrimary().catch(error=>this.devices.log?.(String(error)));});
        if(this.primary&&!this.primary.alive())this.primary=null;
        if(!this.primary&&(role==="off"||this.devices.linked())) {
          const generation=this.generation;const running=await this.devices.primary();
          if(generation!==this.generation||this.stopped){await running?.end();}else {this.primary=running;if(running)this.devices.ready?.();}
        }
        return;
      }
      await this.stopPrimary();
      if(role!=="worker"||!this.devices.linked()){await this.stopWeekly();return;}
      if(this.weekly&&!this.weekly.alive())await this.stopWeekly();
      if(this.weekly)return;
      const now=this.wallNow();
      if (this.nextWeekly !== null && now < this.nextWeekly) return;
      const generation = this.generation;
      let running: DeviceRun | null;
      try {
        running = await this.devices.receiveOnly();
      } catch (error) {
        if (generation === this.generation && !this.stopped) this.rememberWeekly(false);
        throw error;
      }
      if (generation !== this.generation || this.stopped) {
        await running?.end();
        return;
      }
      this.weekly = running;
      if (!running) {
        this.rememberWeekly(false);
        return;
      }
      this.cancelWeekly = this.timers.after(this.settings.whatsappKeepaliveForMs, () => {
        void this.stopWeekly().catch(error => this.devices.log?.(String(error)));
      });
      void (running.authenticated ?? Promise.resolve(true)).then(authenticated => {
        if (this.weekly === running || generation === this.generation) this.rememberWeekly(authenticated);
      }).catch(error => this.devices.log?.(String(error)));
    } finally{this.busy=false;}
  }
  async stop():Promise<void> {
    this.stopped=true;this.cancelPoll?.();this.cancelPoll=null;
    await this.stopPrimary();await this.stopWeekly();
  }
}
