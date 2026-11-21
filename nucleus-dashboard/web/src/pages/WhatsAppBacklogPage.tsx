import PageShell from "@/components/PageShell";
import { usePolling } from "@/lib/hooks";
import { getWhatsAppBacklog } from "@/lib/api/swarm";
import type { WhatsAppBacklogRow } from "@/lib/api/generated/WhatsAppBacklogRow";

export default function WhatsAppBacklogPage() {
  const backlog=usePolling((signal?:AbortSignal)=>getWhatsAppBacklog(signal),30_000);
  return <PageShell title="WhatsApp backlog" subtitle="These messages did not start a turn or receive a reply. Messages older than the backlog limit stay here for you to read."
    actions={<button className="rounded border border-[var(--color-nucleus-border)] px-2.5 py-1 text-xs hover:text-[var(--color-nucleus-accent)]" onClick={backlog.refetch}>refresh</button>}>
    {backlog.error&&<p role="alert" className="mb-4 text-sm text-[var(--color-status-down)]">{backlog.error}</p>}
    <BacklogRecords rows={backlog.data}/>
  </PageShell>;
}
export function BacklogRecords({rows}:{rows:WhatsAppBacklogRow[]|null|undefined}) {
  if(!rows)return <p>loading…</p>;
  if(!rows.length)return <p>No messages were held by the backlog limit.</p>;
  return <div className="space-y-4">{rows.map(row=><article key={`${row.chat_id}:${row.wa_msg_id}`} className="rounded border border-[var(--color-nucleus-border)] p-4 text-sm">
    <h2>{row.chat_id}</h2>
    <p className="mt-1 text-xs text-[var(--color-nucleus-faint)]">{row.wa_timestamp===null?"Message time unavailable":new Date(row.wa_timestamp*1000).toLocaleString()} · received {new Date(row.received_at).toLocaleString()}</p>
    <p className="my-3 whitespace-pre-wrap break-words">{row.text_preview}</p>
    <p className="text-xs">{row.reason==="missing-timestamp"?"No reliable message time was provided.":"Older than the backlog limit."}</p>
  </article>)}</div>;
}
