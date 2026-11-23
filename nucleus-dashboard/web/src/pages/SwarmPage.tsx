import PageShell from "@/components/PageShell";
import {usePolling} from "@/lib/hooks";
import {getSwarm,reviewedApprovals} from "@/lib/api/swarm";
import type {SwarmSnapshot} from "@/lib/api/generated/SwarmSnapshot";
export default function SwarmPage() {
  const s=usePolling((signal?:AbortSignal)=>getSwarm(signal),5_000);
  return <PageShell title="swarm" subtitle="Each dashboard reads its own copy. Unknown or expired answers require checking the other nodes.">
    {s.error&&<p role="alert">{s.error}</p>}
    {s.data?.approval_review_term!=null&&<div className="mb-4 text-sm"><p>The former primary reported waiting approvals. Review and re-request any still needed on this primary.</p><button onClick={()=>reviewedApprovals({term:s.data!.approval_review_term!}).then(s.refetch)} className="rounded border px-3 py-2">I reviewed the approvals</button></div>}
    <SwarmView snapshot={s.data}/>
  </PageShell>;
}
function age(ms:number|null):string {return ms===null?"not determined":`${Math.floor(ms/1000)}s`;}
export function SwarmView({snapshot:s}:{snapshot:SwarmSnapshot|null|undefined}) {
  if(!s)return <p>loading…</p>;
  return <div className="space-y-5 text-sm"><p>{s.state}</p>
    {s.nodes.map(n=><article key={n.name} className="rounded border border-[var(--color-nucleus-border)] p-4 space-y-2">
      <h2 className="text-[var(--color-nucleus-accent)]">{n.name}</h2>
      <p>{n.role} · term {n.term}</p><p>Answer remaining validity: {age(n.remaining_ms)} · clone age: {age(n.clone_age_ms)}</p>
      <p>{n.returning?"returning":"not returning"} · {n.open} open · {n.waiting} waiting · {n.closed} closed</p>
      <p>Confirmed copy: {n.copy}</p>
      <p>Private network key expiry: {n.tailnet_key_expiry_wall===null?"not determined":new Date(n.tailnet_key_expiry_wall).toLocaleString()}</p>
      <div><h3>Last messages sent</h3>{n.last_messages.length===0?<p>none reported</p>:n.last_messages.map((m,i)=><p key={i}>{m}</p>)}</div>
      {n.problems.map((p,i)=><p key={i} className="whitespace-pre-wrap text-[var(--color-status-warn)]">{p}</p>)}
    </article>)}
    <section><h2>Last messages</h2>{s.messages.length===0&&<p>No messages recorded here.</p>}{s.messages.map((m,i)=><div key={i} className="my-2"><p>{m.node} · {m.state} · {new Date(m.at_wall).toLocaleString()}</p><p className="whitespace-pre-wrap break-words">{m.body}</p></div>)}</section>
    <section><h2>History</h2>{s.history.map((h,i)=><p key={i} className="whitespace-pre-wrap">{h}</p>)}</section>
  </div>;
}
