// S9: per-machine process ownership, in the device's private auth folder.
// SQLite releases the write lock on process death; no PID-age heuristic.
import fs from "node:fs";
import path from "node:path";
import { openGatedDb } from "./restore_gate.js";

export const deviceDirectory = (ws: string): string => path.join(ws, "messaging/whatsapp/auth");
export function linkedDevice(ws: string): boolean {
  try {
    if(fs.existsSync(path.join(deviceDirectory(ws),"unlinked.json")))return false;
    const creds=JSON.parse(fs.readFileSync(path.join(deviceDirectory(ws),"creds.json"),"utf8"));
    return creds.registered===true && typeof creds.me?.id==="string" && creds.me.id.length>0;
  } catch {return false;}
}
export function markDeviceUnlinked(ws:string, authDir = deviceDirectory(ws)):void {
  fs.writeFileSync(path.join(authDir,"unlinked.json"),JSON.stringify({unlinked:true}),{mode:0o600});
}
export function clearDeviceUnlinked(ws:string):void {
  fs.rmSync(path.join(deviceDirectory(ws),"unlinked.json"),{force:true});
}
export interface DeviceGuard { release(): void }
export function tryDeviceGuard(ws: string, kind: "bot" | "device"): DeviceGuard | null {
  const dir=deviceDirectory(ws);fs.mkdirSync(dir,{recursive:true,mode:0o700});
  let db:ReturnType<typeof openGatedDb>|null=null;
  try {
    db=openGatedDb(path.join(dir,`${kind}.guard.db`));
    db.exec("PRAGMA busy_timeout=0; BEGIN IMMEDIATE");
    let released=false;
    return {release(){if(released)return;released=true;try{db!.exec("ROLLBACK");}finally{db!.close();}}};
  } catch(error) {
    try{db?.close();}catch{}
    if(/busy|locked/i.test(String(error)))return null;
    throw error;
  }
}
