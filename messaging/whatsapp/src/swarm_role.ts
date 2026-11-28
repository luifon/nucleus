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
  private transportDeadline: { monotonic: number; wall: number } | null = null;
  private cancelLease:(()=>void)|null=null;
  private cancelWeekly:(()=>void)|null=null;
  private cancelPoll:(()=>void)|null=null;
  private busy=false;
  private abandoned=0;
  private state:string|null=null;
  private roleProblem:string|null|undefined;
  private roleProblemSince:number|null=null;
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
  private report(state:string):void {
    if(this.state===state)return;this.state=state;
    this.devices.log?.(`role wait: ${state}`);
  }
  private clockHealth(problem:string|null):void {
    if(this.roleProblem===problem)return;
    const file=path.join(this.ws,"memory/swarm/whatsapp-role-problem.json");
    if(this.roleProblem===undefined) {
      if(problem===null&&!fs.existsSync(file)) {
        this.roleProblem=null;
        return;
      }
      try {
        const previous=JSON.parse(fs.readFileSync(file,"utf8"));
        if(previous?.format===1&&typeof previous.cause==="string"&&Number.isSafeInteger(previous.at_wall)) {
          this.roleProblemSince=previous.at_wall;
        }
      } catch { /* The current clock result replaces missing or unreadable state. */ }
    }
    this.roleProblemSince=problem===null?null:this.roleProblemSince??this.wallNow();
    const line=problem?`the bot cannot read its role: ${problem}; restart the bot`:"the bot can read its role again";
    this.devices.log?.(line);
    try {
      fs.mkdirSync(path.dirname(file),{recursive:true,mode:0o700});
      const tmp=`${file}.${process.pid}.tmp`;
      fs.writeFileSync(tmp,JSON.stringify({format:1,pid:process.pid,cause:problem,line:problem?line:null,at_wall:this.roleProblemSince??this.wallNow()})+"\n",{mode:0o600});
      fs.renameSync(tmp,file);
      this.roleProblem=problem;
    }catch{this.devices.log?.("the bot's role problem state could not be written");}
  }
  private async end(running:DeviceRun|null):Promise<void> {
    if(!running)return;
    let cancel=()=>{};
    try {
      await Promise.race([running.end(),new Promise<void>(resolve=>{
        cancel=this.timers.after(this.settings.whatsappStopTimeoutMs,()=>{
          this.devices.log?.("role wait: device stop exceeded its timeout");resolve();
        });
      })]);
    }finally{cancel();}
  }
  /** Checked at the transport boundary even when the role poll is stalled. */
  allowsTransport(): boolean {
    if (this.stopped || !this.lease) return false;
    const deadline = this.transportDeadline;
    if (!deadline || (this.timers.now() < deadline.monotonic && this.wallNow() < deadline.wall)) return true;
    void this.stopPrimary().catch(error => this.devices.log?.(String(error)));
    return false;
  }
  private clearLease():void {this.cancelLease?.();this.cancelLease=null;this.lease?.release();this.lease=null;this.transportDeadline=null;}
  private async stopPrimary():Promise<void> {
    this.generation++;this.clearLease();const running=this.primary;this.primary=null;
    await this.end(running);
  }
  private async stopWeekly():Promise<void> {
    this.generation++;this.cancelWeekly?.();this.cancelWeekly=null;const running=this.weekly;this.weekly=null;
    await this.end(running);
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
    if (this.lease) this.allowsTransport();
    if(this.busy||this.stopped)return;this.busy=true;
    // One deadline covers the whole tick, including the very first clock
    // read. A failed dependency must not leave the busy latch held forever.
    const bound=15_000+this.settings.whatsappKeepaliveForMs+this.settings.whatsappStopTimeoutMs;
    let expired=false;let cancel=()=>{};let pendingPermit:Permit|null=null;
    let clockRead=false;
    const clock:ClockSource=async()=>{
      const reading=await this.clock();
      clockRead=true;
      this.clockHealth(reading.settingsOk===false||!reading.bootId?(reading.problem??(reading.settingsOk===false?"workspace settings validation failed":"clock boot identity is unavailable")):null);
      return reading;
    };
    const deadline=new Promise<never>((_,reject)=>{
      cancel=this.timers.after(bound,()=>{
        expired=true;this.generation++;this.clearLease();this.abandoned++;
        this.devices.log?.(`role wait: abandoned tick ${this.abandoned} after ${bound} ms`);
        reject(new Error("role tick deadline"));
      });
    });
    const wait=<T>(pending:Promise<T>,late?:(value:T)=>void):Promise<T>=>{
      // Reclaim a grant/device produced by an abandoned operation. Its
      // continuation never gets to install a lease or signal readiness.
      void pending.then(value=>{if(expired)late?.(value);},()=>{});
      return Promise.race([pending,deadline]);
    };
    try {
      const started=this.timers.now(), startedWall=this.wallNow();const role=await wait(connectionRole(this.ws,clock));
      if(this.stopped)return;
      if(!clockRead)this.clockHealth(role==="unknown"?"the [swarm] settings cannot be read":null);
      if(role==="off"||role==="named") {
        const window=Math.min(this.settings.roleWatchEveryMs,this.settings.actMaxMs);
        const next=await wait(permit(this.ws,clock,window,null),value=>{if(value.granted)value.release();});
        if(next.granted)pendingPermit=next;
        let remaining=window-(this.timers.now()-started);
        if(!next.granted||remaining<=0){this.report(`role ${role}; permit waiting`);if(next.granted)next.release();await wait(this.stopPrimary());await wait(this.stopWeekly());return;}
        await wait(this.stopWeekly());remaining=window-(this.timers.now()-started);
        if(remaining<=0){next.release();await wait(this.stopPrimary());return;}
        this.clearLease();this.lease=next;pendingPermit=null;
        if (next.deadlineMs !== null) {
          const authority = next.authorityRemainingMs ?? window;
          this.transportDeadline = { monotonic: started + authority, wall: startedWall + authority };
          if (!this.allowsTransport()) return;
          const armedAt = this.timers.now();
          const armedWall = this.wallNow();
          const stop = () => {
            if (this.lease === next) void this.stopPrimary().catch(error => this.devices.log?.(String(error)));
          };
          this.cancelLease = this.timers.after(remaining, () => {
            if (this.lease !== next || !this.allowsTransport()) return;
            const elapsed = this.timers.now() - armedAt;
            const wallElapsed = this.wallNow() - armedWall;
            if (elapsed - remaining <= 1_000 && wallElapsed - elapsed <= 1_000) {
              stop();
              return;
            }
            const untilExpiry = Math.min(started + authority - this.timers.now(), startedWall + authority - this.wallNow());
            this.cancelLease = this.timers.after(Math.min(window, untilExpiry), stop);
            if (!this.busy) void this.tick().catch(error => {
              this.devices.log?.(String(error));
              stop();
            });
          });
        }
        if(this.primary&&!this.primary.alive())this.primary=null;
        if(!this.primary&&(role==="off"||this.devices.linked())) {
          const generation=this.generation;const running=await wait(this.devices.primary(),value=>{void this.end(value).catch(error=>this.devices.log?.(String(error)));});
          if(generation!==this.generation||this.stopped){await wait(this.end(running));}else {this.primary=running;if(running)this.devices.ready?.();}
        }
        this.report(`role ${role}; ${this.mode}`);
        return;
      }
      this.report(`role ${role}`);
      await wait(this.stopPrimary());
      if(role!=="worker"||!this.devices.linked()){await wait(this.stopWeekly());return;}
      if(this.weekly&&!this.weekly.alive())await wait(this.stopWeekly());
      if(this.weekly)return;
      const now=this.wallNow();
      if (this.nextWeekly !== null && now < this.nextWeekly) return;
      const generation = this.generation;
      let running: DeviceRun | null;
      try {
        running = await wait(this.devices.receiveOnly(),value=>{void this.end(value).catch(error=>this.devices.log?.(String(error)));});
      } catch (error) {
        if (generation === this.generation && !this.stopped) this.rememberWeekly(false);
        throw error;
      }
      if (generation !== this.generation || this.stopped) {
        await wait(this.end(running));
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
    } catch(error) {
      if(!expired)throw error;
      // Clear owned state immediately; cleanup has its own bounded wait.
      void this.stopPrimary().catch(error=>this.devices.log?.(String(error)));
      void this.stopWeekly().catch(error=>this.devices.log?.(String(error)));
    } finally{cancel();pendingPermit?.release();this.busy=false;}
  }
  async stop():Promise<void> {
    this.stopped=true;this.cancelPoll?.();this.cancelPoll=null;
    await this.stopPrimary();await this.stopWeekly();
  }
}
