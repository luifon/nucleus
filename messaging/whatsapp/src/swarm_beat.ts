// ADR-049 package S2: the self-check's evidence that this node's WhatsApp
// connection is up (decision D-S2.1). While the connection is open (a test
// instance: while its file transport runs), the bot writes the wall time to
// memory/swarm/beats/whatsapp every minute. The Rust reporter reads its age
// (core/src/swarm/beat.rs). The file is written only when the folder exists,
// which the reporter creates when [swarm] enabled is on: with the setting
// off, nothing is written.

import fs from "node:fs";
import path from "node:path";

export const BEATS_DIR = "memory/swarm/beats";
export const WHATSAPP_BEAT = "whatsapp";

/** Write the beat now; nothing when the folder does not exist. */
export function writeBeat(workspaceRoot: string, nowMs: number): boolean {
  const dir = path.join(workspaceRoot, BEATS_DIR);
  try {
    if (!fs.statSync(dir).isDirectory()) return false;
  } catch {
    return false;
  }
  const tmp = path.join(dir, `.${WHATSAPP_BEAT}.tmp`);
  try {
    fs.writeFileSync(tmp, String(nowMs));
    fs.renameSync(tmp, path.join(dir, WHATSAPP_BEAT));
    return true;
  } catch {
    return false;
  }
}

/** Writes the beat at once and every `everyMs` between up() and down(). */
export class WhatsAppBeat {
  private timer: ReturnType<typeof setInterval> | null = null;
  constructor(
    private readonly workspaceRoot: string,
    private readonly everyMs = 60_000,
    private readonly now: () => number = Date.now,
  ) {}

  up(): void {
    writeBeat(this.workspaceRoot, this.now());
    if (this.timer) return;
    this.timer = setInterval(() => writeBeat(this.workspaceRoot, this.now()), this.everyMs);
    this.timer.unref?.();
  }

  down(): void {
    if (this.timer) clearInterval(this.timer);
    this.timer = null;
  }

  get running(): boolean {
    return this.timer !== null;
  }
}
