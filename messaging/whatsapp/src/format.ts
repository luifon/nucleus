// Shared outbound-message formatting (ADR-020).

/** Format an outbound message so it's distinguishable from the user's own
 *  typed messages in the same self-group: bold body + persona signature.
 *  WhatsApp bold uses single asterisks and DOES NOT cross newlines
 *  reliably — wrap each non-empty line individually. */
export function formatReply(body: string, personaName: string): string {
  const bolded = body
    .split("\n")
    .map((line) => (line.trim() ? `*${line}*` : line))
    .join("\n");
  return `${bolded}\n\n*— ${personaName}*`;
}
