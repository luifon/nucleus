// Operator-only pairing; no bot store, turn, drain or message handler.
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import pino from "pino";
import qrcode from "qrcode-terminal";
import { Browsers, useMultiFileAuthState, makeCacheableSignalKeyStore, DisconnectReason } from "@whiskeysockets/baileys";
import type { Boom } from "@hapi/boom";
import * as wa from "./wa_socket.js";
import { enterScriptGate, binaryClock, permit, readSettings } from "./swarm_gate.js";
import { findNucleusBin } from "./config.js";
import { clearDeviceUnlinked, deviceDirectory } from "./device_guard.js";
import { enterInstance, exitIfTestInstance } from "./instance.js";
import { exitWhileGateClosed } from "./restore_gate.js";
import { installConsoleKeyFilter } from "./key_redaction.js";
import { resolveWaVersion, waVersionCachePath } from "./wa_version.js";

export async function linkDevice(workspace:string):Promise<void> {
  installConsoleKeyFilter();
  const instance=enterInstance("whatsapp-link",workspace);const ws=instance.root;
  exitWhileGateClosed(ws,"whatsapp-link");exitIfTestInstance(instance,"whatsapp-link");
  const settings=readSettings(ws);if(!settings)throw Error("the [swarm] settings cannot be read");
  const bin=findNucleusBin(ws);await enterScriptGate("whatsapp-link",ws,bin,settings.whatsappLinkTimeoutMs);
  let live:Awaited<ReturnType<typeof wa.openSocket>>|null=null;
  const cancelWindow=wa.socketWindow(settings.whatsappLinkTimeoutMs,()=>{void wa.disconnectSocket(live);console.error("the pairing window ended; run the command again when ready");process.exit(5);});
  const logger=pino({level:"silent"});
  try {
    fs.mkdirSync(deviceDirectory(ws),{recursive:true,mode:0o700});
    while(true) {
      const {state,saveCreds}=await useMultiFileAuthState(deviceDirectory(ws));
      const {version}=await resolveWaVersion({cachePath:waVersionCachePath(ws)});
      live=await wa.openSocket({version,auth:{creds:state.creds,keys:makeCacheableSignalKeyStore(state.keys,logger)},browser:Browsers.macOS("Chrome"),markOnlineOnConnect:false,syncFullHistory:false,logger},
        (max,key)=>permit(ws,binaryClock(bin??"nucleus",ws),max,key),settings.whatsappConnectTimeoutMs);
      const current=live;wa.onEvent(current,"creds.update",saveCreds);
      const result=await new Promise<"linked"|"restart">((resolve,reject)=>{
        wa.onEvent(current,"connection.update",update=>{
          if(update.qr){console.log("On this node: Linked Devices → Link a Device");qrcode.generate(update.qr,{small:true});}
          if(update.connection==="open")resolve("linked");
          if(update.connection==="close"){
            const reason=(update.lastDisconnect?.error as Boom|undefined)?.output?.statusCode;
            if(reason===DisconnectReason.restartRequired)resolve("restart");else reject(Error("the pairing connection closed; this machine's credentials were not removed"));
          }
        });
      });
      await saveCreds();await wa.disconnectSocket(current);live=null;
      if(result==="linked"){clearDeviceUnlinked(ws);console.log("This node's device is linked; its credentials stay on this machine");return;}
    }
  }finally{cancelWindow();await wa.disconnectSocket(live);}
}
if(process.argv[1]&&path.resolve(process.argv[1])===fileURLToPath(import.meta.url)) {
  const at=process.argv.indexOf("--workspace");
  if(at<0||!process.argv[at+1]){console.error("use nucleus swarm whatsapp-link on the node being linked");process.exitCode=2;}
  else void linkDevice(path.resolve(process.argv[at+1])).catch(error=>{console.error(String(error));process.exitCode=1;});
}
