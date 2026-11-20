// Package S3: the bot's one Discord alert function takes its permit before
// the request and runs at most the permit's maximum.

import { test } from "node:test";
import assert from "node:assert/strict";
import { ALERT_MAX_MS, alertDiscordHome } from "./discord_alert.js";

test("a Discord alert that waits at the send gate makes no request", async () => {
  const saved = { fetch: globalThis.fetch, token: process.env.DISCORD_BOT_TOKEN, channel: process.env.DISCORD_HOME_CHANNEL_ID };
  process.env.DISCORD_BOT_TOKEN = "t";
  process.env.DISCORD_HOME_CHANNEL_ID = "1";
  let calls = 0;
  globalThis.fetch = (async () => {
    calls++;
    return new Response("{}", { status: 200 });
  }) as typeof fetch;
  try {
    const asked: number[] = [];
    await alertDiscordHome("x", async (maxMs) => {
      asked.push(maxMs);
      return { granted: false, refusal: "names-other", text: "waits (send gate): names-other" };
    });
    assert.deepEqual([calls, asked], [0, [ALERT_MAX_MS]]);
    await alertDiscordHome("x", async (maxMs) => ({ granted: true, maxMs, deadlineMs: null, release() {} }));
    assert.equal(calls, 1);
  } finally {
    globalThis.fetch = saved.fetch;
    if (saved.token === undefined) delete process.env.DISCORD_BOT_TOKEN;
    else process.env.DISCORD_BOT_TOKEN = saved.token;
    if (saved.channel === undefined) delete process.env.DISCORD_HOME_CHANNEL_ID;
    else process.env.DISCORD_HOME_CHANNEL_ID = saved.channel;
  }
});
