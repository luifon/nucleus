import { Link } from "react-router-dom";
import { RefreshCw, ArrowRight, AlertTriangle } from "lucide-react";
import PageShell from "@/components/PageShell";
import { usePolling } from "@/lib/hooks";
import { getNeedsYou, type NeedsYouLine, type NeedsYouList } from "@/lib/api";
import { groupByKind, safeRoute, waitingCount } from "@/lib/needsYou";

// ADR-046 — everything that waits on the operator, built by code from each
// source's store. Every line and recommendation is code-written; a
// source's own recommendation text is shown labelled. Reading needs no
// confirmation; acting happens on each item's own page.
const POLL_MS = 60_000;

export default function NeedsYouPage() {
  const list = usePolling((signal?: AbortSignal) => getNeedsYou(signal), POLL_MS);
  return <NeedsYouView data={list.data} error={list.error} loading={list.loading} onRefresh={list.refetch} />;
}

/** The page for a fetched list (rendered on its own by the page tests). */
export function NeedsYouView({
  data,
  error,
  loading,
  onRefresh,
}: {
  data: NeedsYouList | null | undefined;
  error: string | null | undefined;
  loading: boolean;
  onRefresh: () => void;
}) {
  const list = { data, error, loading, refetch: onRefresh };
  const groups = groupByKind(list.data?.lines ?? []);
  const count = waitingCount(list.data);

  return (
    <PageShell
      title={
        <>
          needs you <span className="text-[var(--color-nucleus-faint)]">/ what waits on you</span>
        </>
      }
      subtitle="Built by code from every source; each line links to the page where you act on it."
      actions={
        <button
          onClick={list.refetch}
          className="flex items-center gap-1.5 rounded border border-[var(--color-nucleus-border)] px-2.5 py-1 text-xs text-[var(--color-nucleus-faint)] hover:text-[var(--color-nucleus-accent)]"
        >
          <RefreshCw size={12} strokeWidth={1.75} />
          refresh
        </button>
      }
    >
      {list.error && <div className="mb-4 text-sm text-[var(--color-status-down)]">{list.error}</div>}

      {(list.data?.unreadable ?? []).map((s) => (
        <div
          key={s}
          className="mb-3 flex items-center gap-2 rounded border border-[var(--color-status-warn)] px-3 py-2 text-sm text-[var(--color-status-warn)]"
        >
          <AlertTriangle size={14} strokeWidth={1.75} />
          could not read {s}; the list may be incomplete
        </div>
      ))}

      {list.loading && !list.data ? (
        <div className="text-sm text-[var(--color-nucleus-faint)]">loading…</div>
      ) : count === 0 && !list.error ? (
        <div className="text-sm text-[var(--color-nucleus-faint)]">Nothing waits on you.</div>
      ) : (
        <div className="space-y-6">
          {groups.map((g) => (
            <section key={g.kind}>
              <h2 className="mb-2 text-[11px] uppercase tracking-widest text-[var(--color-nucleus-faint)]">
                {g.label} <span className="opacity-70">({g.lines.length})</span>
              </h2>
              <ul className="space-y-1.5">
                {g.lines.map((l) => (
                  <NeedsYouRow key={`${l.kind}:${l.number}`} line={l} />
                ))}
              </ul>
            </section>
          ))}
        </div>
      )}
    </PageShell>
  );
}

function NeedsYouRow({ line }: { line: NeedsYouLine }) {
  return (
    <li className="rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-surface)] px-3 py-2">
      <Link
        to={safeRoute(line.route)}
        className="group flex flex-wrap items-baseline gap-x-2 gap-y-1 text-sm hover:text-[var(--color-nucleus-accent)]"
      >
        <span className="text-[var(--color-nucleus-accent)]">#{line.number}</span>
        <span>{line.state}</span>
        <ArrowRight size={12} strokeWidth={1.75} className="self-center text-[var(--color-nucleus-faint)]" />
        <span className="font-medium">{line.recommendation}</span>
        {line.since && (
          <span className="ml-auto text-xs text-[var(--color-nucleus-faint)]">
            since {new Date(line.since).toLocaleString()}
          </span>
        )}
      </Link>
      {line.source_text && line.source_label && (
        <details className="mt-1.5 text-xs text-[var(--color-nucleus-faint)]">
          <summary className="cursor-pointer select-none">{line.source_label}</summary>
          <p className="mt-1 whitespace-pre-wrap break-words">{line.source_text}</p>
        </details>
      )}
    </li>
  );
}
