// Direct Discord REST helper for one-line alerts from the WhatsApp bot.
// Mirrors core/src/discord_sdk.rs::send_announcement in shape: same endpoint,
// same headers, suppresses URL embeds. Used by the connection-rot watchdog
// to post a heads-up before process.exit(1) so the operator finds out via
// Discord, not just by noticing failed reminder deliveries.
//
// Logs but never throws — callers (notably the exit path) shouldn't fail
// because Discord is also misbehaving.

import pino from "pino";
import type { Decision } from "./swarm_gate.js";

const log = pino({ level: process.env.NUCLEUS_LOG ?? "info" });

const SUPPRESS_EMBEDS = 4;

/** The time limit of one alert post (package S3: its permit's maximum). */
export const ALERT_MAX_MS = 5_000;

/** Post `body` to the Discord home channel. Package S3: `gate` is asked
 *  immediately before the post with ALERT_MAX_MS; a refusal posts nothing. */
export async function alertDiscordHome(body: string, gate: (maxMs: number) => Promise<Decision>): Promise<void> {
  const permit = await gate(ALERT_MAX_MS);
  if (!permit.granted) {
    log.info({ refusal: permit.refusal }, "discord_alert: waits at the send gate — not posted");
    return;
  }
  const token = process.env.DISCORD_BOT_TOKEN;
  const channelId = process.env.DISCORD_HOME_CHANNEL_ID;
  if (!token || !channelId) {
    log.warn(
      { hasToken: !!token, hasChannel: !!channelId },
      "discord_alert: skipping — DISCORD_BOT_TOKEN or DISCORD_HOME_CHANNEL_ID unset",
    );
    return;
  }
  try {
    const res = await fetch(
      `https://discord.com/api/v10/channels/${channelId}/messages`,
      {
        method: "POST",
        headers: {
          "Authorization": `Bot ${token}`,
          "Content-Type": "application/json",
        },
        body: JSON.stringify({ content: body, flags: SUPPRESS_EMBEDS }),
        // This sits on exit paths (connection-rot, drain watchdog) — a
        // hung Discord call must never block the respawn.
        signal: AbortSignal.timeout(permit.maxMs),
      },
    );
    if (!res.ok) {
      const text = await res.text().catch(() => "");
      log.warn(
        { status: res.status, text: text.slice(0, 200) },
        "discord_alert: POST failed",
      );
      return;
    }
    log.info("discord_alert: posted");
  } catch (e) {
    log.warn({ err: (e as Error).message }, "discord_alert: fetch threw");
  }
}
