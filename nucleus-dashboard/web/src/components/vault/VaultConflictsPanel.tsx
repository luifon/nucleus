import { useSearchParams } from "react-router-dom";
import { useFetch } from "@/lib/hooks";
import { listVaultConflicts, type VaultConflict } from "@/lib/api";
import { FOCUS_RING, focusId, rowFocus, useScrollIntoView, type RowFocus } from "@/lib/focus";

// ADR-047 §5 sync conflicts the resolver could not merge, read from
// `vault_sync.db`. The "what needs you" line `/vault?conflict=N` opens this
// tab and marks conflict N, or says it is not open any more. Merging is
// done by hand in the vault; this page only reads.

export default function VaultConflictsPanel({ refreshKey }: { refreshKey: number }) {
  const [params] = useSearchParams();
  const list = useFetch((signal) => listVaultConflicts(signal), [refreshKey]);
  const focus = rowFocus(params.get("conflict"), list.data ? list.data.map((c) => c.id) : null);
  useScrollIntoView(focus?.found ? focusId("conflict", focus.id) : null);
  return <VaultConflictsView data={list.data} error={list.error} loading={list.loading} focus={focus} />;
}

/** The tab for a fetched list (rendered on its own by the tests). */
export function VaultConflictsView({
  data,
  error,
  loading,
  focus,
}: {
  data: VaultConflict[] | null | undefined;
  error: string | null | undefined;
  loading: boolean;
  focus: RowFocus | null;
}) {
  if (error) {
    return (
      <div className="rounded border border-[var(--color-status-down)] bg-[var(--color-nucleus-surface)] px-3 py-2 text-sm text-[var(--color-status-down)]">
        {error}
      </div>
    );
  }
  if (loading && !data) return <div className="text-sm text-[var(--color-nucleus-faint)]">fetching…</div>;
  const rows = data ?? [];
  return (
    <>
      {focus && focus.loaded && !focus.found && (
        <div className="mb-3 rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-surface)] px-3 py-2 text-xs text-[var(--color-nucleus-faint)]">
          conflict #{focus.id} is not open (it was merged or resolved)
        </div>
      )}
      {rows.length === 0 ? (
        <div className="rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-surface)] px-3 py-6 text-sm text-[var(--color-nucleus-faint)]">
          No open sync conflicts.
        </div>
      ) : (
        <ul className="space-y-1.5">
          {rows.map((c) => (
            <li
              key={c.id}
              id={focusId("conflict", c.id)}
              className={`rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-surface)] px-3 py-2 text-sm${
                focus?.found && focus.id === c.id ? ` ${FOCUS_RING}` : ""
              }`}
            >
              <div className="flex flex-wrap items-baseline gap-x-2 gap-y-1">
                <span className="text-[var(--color-nucleus-accent)]">#{c.id}</span>
                <span className="font-medium">{c.note_path ?? "(excluded note)"}</span>
                <span className="ml-auto text-xs text-[var(--color-nucleus-faint)]">
                  since {new Date(c.detected_at).toLocaleString()}
                </span>
              </div>
              <div className="mt-1 text-xs text-[var(--color-nucleus-faint)]">
                {c.reason}
                {c.conflict_path && (
                  <>
                    {" · copy "}
                    <code>{c.conflict_path}</code> (device {c.device})
                  </>
                )}
              </div>
            </li>
          ))}
        </ul>
      )}
    </>
  );
}
