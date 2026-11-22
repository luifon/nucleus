// One-shot send. Reuses the paired auth state, opens a connection, sends a
// single message, and exits cleanly.
//
// Usage: npm run send -- <target> <message...>
//   target: the operator's DM (digits of a WHATSAPP_ALLOWED_DM_JIDS entry, or
//           its JID) or a configured group (its JID or its name). Any other
//           target is refused before a connection opens, whoever the caller
//           is (target_policy.ts, ADR-033).
//
// The bot identity is whatever account is currently paired. The message
// appears as that account sent it.

import {
  useMultiFileAuthState,
  makeCacheableSignalKeyStore,
  Browsers,
} from "@whiskeysockets/baileys";
import * as wa from "./wa_socket.js";
import pino from "pino";
import { installConsoleKeyFilter } from "./key_redaction.js";
import { exitWhileGateClosed } from "./restore_gate.js";
import { enterInstance, exitIfTestInstance, whatsappAuthDir, requireInstanceCheck } from "./instance.js";
import { resolveWaVersion, waVersionCachePath } from "./wa_version.js";
import { ChatSessionStore } from "./db.js";
import { SentMessageStore } from "./sent_store.js";
import path from "node:path";
import { findNucleusBin, loadConfig } from "./config.js";
import { refuseUnlessAllowed } from "./caller_guard.js";
import { enqueueRefusal, GroupAllowlist, isOperatorDm, resolveTarget, sendToAllowedTarget, testGroupSocketOptions } from "./target_policy.js";
import { enterScriptGate, requirePermit } from "./swarm_gate.js";
import { withTimeout } from "./outbound_drain.js";

const log = pino({ level: process.env.NUCLEUS_LOG ?? "info" });
const baileysLogger = pino({ level: "silent" });
// libsignal prints Signal session state (private keys) through the console.
installConsoleKeyFilter();

/** Exit with status 3: the target is not the operator's DM or a
 *  configured group. */
function refuseTarget(target: string, reason: string): never {
  console.error(`send: refused — ${JSON.stringify(target)} is not the operator's DM or a configured group: ${reason} (ADR-033).`);
  process.exit(3);
}

async function main() {
  // ADR-049: the root this script uses, refused when it differs in kind
  // from the roots it was started in (instance.ts).
  const instance = enterInstance("send", path.resolve(import.meta.dirname, "..", "..", ".."));
  const workspaceRoot = instance.root;
  const config = loadConfig(workspaceRoot, false);
  const args = process.argv.slice(2);
  if (args.length < 2) {
    console.error("usage: npm run send -- <target> <message...>");
    process.exit(2);
  }
  // `dm` is the operator's DM (the first WHATSAPP_ALLOWED_DM_JIDS entry).
  const target = args[0] === "dm" && config.testWhatsApp.mode !== "group" ? ([...config.allowedDmSenders][0] ?? "") : args[0];
  const message = args.slice(1).join(" ");
  // Only the operator's DM or a configured group, whoever the caller is. A
  // group JID that is not configured by JID may still be a configured group
  // by name: that is decided from the group list once connected.
  const early = config.testWhatsApp.mode === "group" ? enqueueRefusal(target, config) : target.endsWith("@g.us") ? null : enqueueRefusal(target, config);
  if (early) refuseTarget(target, early);
  // Direct sends are for the operator's own terminal only (ADR-033).
  refuseUnlessAllowed("send", "send", config.dbPath);

  exitWhileGateClosed(workspaceRoot, "send");
  // ADR-049 §6 step 2: file is the default; S14 allows one confirmed group.
  if (config.testWhatsApp.mode === "group") requireInstanceCheck(true, config.nucleusBin, workspaceRoot);
  else exitIfTestInstance(instance, "send");
  // Package S3, decision D-S9.3: only on the primary, only with the bot
  // stopped, and within the send gate's permit.
  await enterScriptGate("send", workspaceRoot, findNucleusBin(workspaceRoot));
  const authDir = whatsappAuthDir(workspaceRoot, config.testWhatsApp);
  const { state, saveCreds } = await useMultiFileAuthState(authDir);
  const { version } = await resolveWaVersion({ cachePath: waVersionCachePath(workspaceRoot), maxAgeMs: config.link.waVersionMaxAgeMs, log });

  const sock = await wa.openScriptSocket({
    ...testGroupSocketOptions(config),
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
      const { connection } = update;
      if (connection === "open") {
        try {
          const groups = config.testWhatsApp.mode === "group" || isOperatorDm(target, config)
            ? new GroupAllowlist(config)
            : new GroupAllowlist(
                config,
                Object.entries(await wa.groupsParticipating(sock)).map(([jid, meta]) => ({
                  jid,
                  subject: meta?.subject ?? "",
                })),
              );
          const jid = resolveTarget(target, config, groups);
          if (!jid) {
            wa.endSocket(sock, undefined);
            refuseTarget(target, "no configured group has this JID or name");
          }

          log.info({ jid, len: message.length }, "send: dispatching message");
          const sent = await sendToAllowedTarget(target, { text: message }, config, groups, async (to, content) => {
            const permit = await requirePermit(workspaceRoot, 20_000);
            try {
              return await withTimeout(wa.sendMessage(sock, to, content, undefined, permit), permit.maxMs);
            } finally {
              permit.release();
            }
          });
          log.info({ id: sent?.key.id, jid }, "send: ok");
          // The bot answers later retry requests for this message from the
          // stored content (sent_store.ts); best-effort.
          try {
            new ChatSessionStore(config.dbPath);
            new SentMessageStore(config.dbPath, { retentionMs: config.link.sentRetentionMs }).record(sent);
          } catch (e) {
            log.warn({ err: (e as Error).message }, "send: could not store the sent message");
          }
          // Give the server a moment to flush before we close.
          await new Promise((r) => setTimeout(r, 1500));
          // end() closes the socket without invalidating the linked device —
          // logout() would unlink and force re-pairing on the next run.
          wa.endSocket(sock, undefined);
          resolve();
        } catch (e) {
          wa.endSocket(sock, undefined);
          reject(e);
        }
      }
      // Other connection states (close, connecting) we ignore — we initiate
      // close ourselves after the send completes; nothing else to handle here.
    });
  });
}

main()
  .then(() => process.exit(0))
  .catch((e) => {
    log.fatal({ err: e?.message ?? e }, "send: failed");
    process.exit(1);
  });
