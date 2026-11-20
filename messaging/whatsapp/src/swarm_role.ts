// ADR-049 package S7 leaves this one hook for package S9: the WhatsApp bot
// connects only on the primary, as the Discord bot does since S7. Until S9
// it returns true and the bot connects as before; on a worker the send gate
// (swarm_gate.ts) already refuses every send, and the shared databases are
// read-only there (package S4). `[swarm]` must not be on for a live instance
// before S9 (config::SWARM_TAKEOVER_COMPLETE).

/** Whether the bot connects to WhatsApp on this node (package S9). */
export function connectsOnThisNode(): boolean {
  return true;
}
