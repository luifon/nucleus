// S9: per-machine process ownership, in the device's private auth folder.
// SQLite releases the write lock on process death; no PID-age heuristic.
import fs from "node:fs";
import path from "node:path";
import { openCheckedDb } from "./legacy_state.js";

export const deviceDirectory = (ws: string): string => path.join(ws, "messaging/whatsapp/auth");
export interface DeviceGuard { release(): void }
export function tryDeviceGuard(ws: string, kind: "bot" | "device"): DeviceGuard | null {
  const dir=deviceDirectory(ws);fs.mkdirSync(dir,{recursive:true,mode:0o700});
  let db:ReturnType<typeof openCheckedDb>|null=null;
  try {
    db=openCheckedDb(path.join(dir,`${kind}.guard.db`));
    db.exec("PRAGMA busy_timeout=0; BEGIN IMMEDIATE");
    let released=false;
    return {release(){if(released)return;released=true;try{db!.exec("ROLLBACK");}finally{db!.close();}}};
  } catch(error) {
    try{db?.close();}catch{}
    if(/busy|locked/i.test(String(error)))return null;
    throw error;
  }
}

/** Hold the device for a diagnostic until the process exits. */
export function reserveDevice(name: string, workspaceRoot: string): void {
  const bot = tryDeviceGuard(workspaceRoot, "bot");
  if (!bot) {
    console.error(`${name}: stop the bot before using its device`);
    process.exit(4);
  }
  const device = tryDeviceGuard(workspaceRoot, "device");
  if (!device) {
    bot.release();
    console.error(`${name}: the WhatsApp device is in use`);
    process.exit(4);
  }
  process.once("exit", () => {
    device.release();
    bot.release();
  });
}
