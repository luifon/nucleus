// One-shot group lister. Reuses the paired auth state, opens a connection,
// dumps the user's currently-participating groups, and exits cleanly.
//
// Usage: npm run list-groups
//
// IMPORTANT: stop the running WhatsApp service first (launchctl stop dev.nucleus.whatsapp
// or similar). Two concurrent Baileys connections from the same auth dir
// will race each other.

import {
  useMultiFileAuthState,
  makeCacheableSignalKeyStore,
  Browsers,
} from "@whiskeysockets/baileys";
import * as wa from "./wa_socket.js";
import pino from "pino";
import { installConsoleKeyFilter } from "./key_redaction.js";
import { exitWhileGateClosed } from "./restore_gate.js";
import { enterInstance, exitIfTestInstance } from "./instance.js";
import { resolveWaVersion, waVersionCachePath } from "./wa_version.js";
import path from "node:path";
import { enterScriptGate } from "./swarm_gate.js";
import { findNucleusBin } from "./config.js";

const log = pino({ level: process.env.NUCLEUS_LOG ?? "info" });
const baileysLogger = pino({ level: "silent" });
// libsignal prints Signal session state (private keys) through the console.
installConsoleKeyFilter();

async function main() {
  // ADR-049: the root this script uses, refused when it differs in kind
  // from the roots it was started in (instance.ts).
  const instance = enterInstance("list-groups", path.resolve(import.meta.dirname, "..", "..", ".."));
  const workspaceRoot = instance.root;
  // The login state belongs to the live control plane (ADR-047 review M1).
  exitWhileGateClosed(workspaceRoot, "list-groups");
  // ADR-049 §6 step 2: a test instance opens no WhatsApp connection.
  exitIfTestInstance(instance, "list-groups");
  // Package S3, decision D-S9.3: only on the primary, only with the bot
  // stopped, and within the send gate's permit.
  await enterScriptGate("list-groups", workspaceRoot, findNucleusBin(workspaceRoot));

  const authDir = path.join(workspaceRoot, "messaging/whatsapp/auth");
  const { state, saveCreds } = await useMultiFileAuthState(authDir);
  const { version } = await resolveWaVersion({ cachePath: waVersionCachePath(workspaceRoot), log });

  const sock = await wa.openScriptSocket({
    version,
    auth: {
      creds: state.creds,
      keys: makeCacheableSignalKeyStore(state.keys, baileysLogger),
    },
    browser: Browsers.macOS("Chrome"),
    markOnlineOnConnect: false,
    syncFullHistory: false,
    logger: baileysLogger as any,
  },workspaceRoot,findNucleusBin(workspaceRoot));
  wa.onEvent(sock,"creds.update", saveCreds);

  await new Promise<void>((resolve, reject) => {
    wa.onEvent(sock,"connection.update", async (update) => {
      if (update.connection === "open") {
        try {
          const groups = await wa.groupsParticipating(sock);
          const rows = Object.entries(groups)
            .map(([jid, meta]: [string, any]) => ({
              jid,
              name: (meta?.subject ?? "").trim(),
              participants: (meta?.participants ?? []).length,
            }))
            .sort((a, b) => a.name.localeCompare(b.name));

          // Print as a clean table for human eyeballs + JSON for parsing.
          console.log("\nParticipating groups:");
          console.log("====================");
          for (const r of rows) {
            console.log(`  ${r.name.padEnd(40)} ${String(r.participants).padStart(3)}p  ${r.jid}`);
          }
          console.log("");
          console.log(JSON.stringify({ groups: rows }, null, 2));

          await new Promise((r) => setTimeout(r, 1000));
          wa.endSocket(sock, undefined);
          resolve();
        } catch (e) {
          reject(e);
        }
      }
    });
  });
}

main()
  .then(() => process.exit(0))
  .catch((e) => {
    log.fatal({ err: e?.message ?? e }, "list-groups: failed");
    process.exit(1);
  });
