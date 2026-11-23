import { useState } from "react";
import PageShell from "@/components/PageShell";
import InlineConfirm from "@/components/InlineConfirm";
import { usePolling } from "@/lib/hooks";
import { getReturnBoard, decideReturn, undoReturn } from "@/lib/api/swarm";
import type { ReturnBoard } from "@/lib/api/generated/ReturnBoard";
import type { ReconcileAction } from "@/lib/api/generated/ReconcileAction";

const labels: Record<ReconcileAction, string> = {
  "keep-primary": "Keep the primary's row",
  "insert-as-new": "Add as a separate row",
  "apply-update": "Apply the returning version",
  "ask-operator": "Leave for the operator",
};
type Decision = { record: string; action: ReconcileAction } | { record: string; undo: true };
const button = "rounded border border-[var(--color-nucleus-border)] px-2.5 py-1 text-xs hover:text-[var(--color-nucleus-accent)] disabled:opacity-40";
export default function SwarmReturnsPage() {
  const board = usePolling((signal?: AbortSignal) => getReturnBoard(signal), 30_000);
  const [pending, setPending] = useState<Decision | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  async function apply() {
    if (!pending || busy) return;
    setBusy(true); setError(null);
    try {
      if ("undo" in pending) await undoReturn({ record: pending.record });
      else await decideReturn(pending);
      setPending(null); board.refetch();
    } catch (e) { setError(String(e)); }
    finally { setBusy(false); }
  }
  return <PageShell title="node returns" subtitle="Review each record on the primary. Every offered decision is built by code." actions={<button className={button} onClick={board.refetch}>refresh</button>}>
    {(error || board.error) && <p role="alert" className="mb-4 text-sm text-[var(--color-status-down)]">{error || board.error}</p>}
    {pending && <InlineConfirm message={"undo" in pending ? "Undo this decision and return the record for review?" : `${labels[pending.action]}?`} confirmLabel="confirm" cancelLabel="cancel" busy={busy} onConfirm={() => void apply()} onCancel={() => setPending(null)} />}
    <ReturnRecords data={board.data} busy={busy} onDecide={setPending} />
    <h2 className="mb-2 mt-6 text-xs uppercase tracking-widest text-[var(--color-nucleus-faint)]">decision history</h2>
    {(board.data?.history ?? []).map((h) => <article key={h.id} className="mb-3 rounded border border-[var(--color-nucleus-border)] p-4 text-sm">
      <p>{h.node} · {h.action} · {h.decided_by} · {h.state}</p>
      {h.cannot_undo && <p>Cannot be undone: {h.cannot_undo}</p>}
      <details><summary>evidence</summary><pre className="whitespace-pre-wrap break-words">{h.evidence}</pre></details>
      {h.state === "applied" && !h.cannot_undo && <button className={button} disabled={busy} onClick={() => setPending({ record: h.id, undo: true })}>undo decision</button>}
    </article>)}
  </PageShell>;
}
export function ReturnRecords({ data, busy, onDecide }: { data: ReturnBoard | null | undefined; busy: boolean; onDecide: (d: Decision) => void }) {
  if (!data) return <p>loading…</p>;
  if (!data.records.length) return <p>No records wait for your decision.</p>;
  return <div className="space-y-4">{data.records.map((r) => <article key={r.id} className="rounded border border-[var(--color-nucleus-border)] p-4 text-sm">
    <h2>{r.node} · {r.db} · {r.table} · {r.op}</h2><p>{r.why}</p>
    {r.dependencies.length > 0 && <details open><summary>Dependency group · these parent rows are decided with this record</summary><pre className="whitespace-pre-wrap break-words">{JSON.stringify(r.dependencies, null, 2)}</pre></details>}
    <div className="my-3 grid gap-3 md:grid-cols-2">{[["Returning version", r.returning_after], ["Primary now", r.primary_now]].map(([label, row]) => <details key={String(label)} open><summary>{String(label)}</summary><pre className="whitespace-pre-wrap break-words">{JSON.stringify(row, null, 2)}</pre></details>)}</div>
    <div className="flex flex-wrap gap-2">{r.options.filter((a) => a !== "ask-operator").map((a) => <div key={a}><button className={button} disabled={busy} onClick={() => onDecide({ record: r.id, action: a })}>{labels[a]}</button>{r.cannot_undo[a] && <p className="mt-1 text-xs">Cannot be undone: {r.cannot_undo[a]}</p>}</div>)}</div>
    {r.insert_withheld && <p className="mt-2 text-xs">{r.insert_withheld}</p>}
  </article>)}</div>;
}
