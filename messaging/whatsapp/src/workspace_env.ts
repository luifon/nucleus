// The bot never contacts the decider: its local Rust policy checks read
// the reporter's current URL from .env. Do not pass a URL imported at bot
// startup as though it were an explicit launch override. Other imported
// values stay intact: those still describe the bot's own active config.
import fs from "node:fs";
import path from "node:path";
const imported=new Map<string,Map<string,string>>();
function root(ws:string):string {try{return fs.realpathSync(ws);}catch{return path.resolve(ws);}}
export function importWorkspaceEnv(ws:string,key:string,value:string):void {
  if(process.env[key]!==undefined)return;
  process.env[key]=value;
  if(key!=="NUCLEUS_DECIDER_URL")return;
  const id=root(ws);let values=imported.get(id);
  if(!values){values=new Map();imported.set(id,values);}values.set(key,value);
}
export function workspaceChildEnv(ws:string):NodeJS.ProcessEnv {
  const env={...process.env};
  for(const [key,value] of imported.get(root(ws))??[]) {
    if(env[key]===value)delete env[key];
  }
  return env;
}
