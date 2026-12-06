import os from "node:os";
import path from "node:path";

/** Use the configured workspace, with the checkout as the default. */
export function enterInstance(_script: string, checkout: string): { root: string } {
  return { root: process.env.NUCLEUS_WORKSPACE_ROOT?.trim() || checkout };
}

export function claudeHome(): string {
  return path.join(os.homedir(), ".claude");
}
