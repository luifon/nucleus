import { listAutoEdits, type AutoEdit } from "@/lib/api/agents";
import { useFetch } from "@/lib/hooks";
import { FOCUS_RING, focusId, useScrollIntoView } from "@/lib/focus";

// ADR-042 §6 automatic edits on the agents page, newest first. The ADR-046
// daily list links each edit as `/agents?auto_edit=N`; the linked edit is
// marked and scrolled to. A revert stays a terminal command
// (`nucleus skills revert N`).

const BOX =
  "rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-surface)] px-3 py-2 text-xs";
const FAINT = "text-[var(--color-nucleus-faint)]";

export default function AutoEditsSection({ focus, kind }: { focus: number | null; kind?: AutoEdit["kind"] }) {
  const edits = useFetch(() => listAutoEdits());
  const visibleEdits = (edits.data ?? []).filter((edit) => kind === undefined || edit.kind === kind);
  const found = focus !== null && visibleEdits.some((e) => e.id === focus);
  useScrollIntoView(found ? focusId("auto-edit", focus!) : null);
  if (edits.error) return <div className={`${BOX} text-[var(--color-status-down)]`}>{edits.error}</div>;
  if (!edits.data) return null;
  return <AutoEditsView list={visibleEdits} focus={focus} />;
}

/** The list for loaded edits (static-render tested). */
export function AutoEditsView({ list, focus }: { list: AutoEdit[]; focus: number | null }) {
  const found = focus !== null && list.some((e) => e.id === focus);
  if (list.length === 0 && focus === null) return null;
  return (
    <section className="space-y-2">
      <div className="flex items-baseline gap-2">
        <h2 className="text-sm text-[var(--color-nucleus-accent)]">┌── automatic edits</h2>
        <span className={`text-[11px] opacity-70 ${FAINT}`}>skill and knowledge edits applied without you (ADR-042 §6)</span>
      </div>
      {focus !== null && !found && <div className={`${BOX} ${FAINT}`}>automatic edit #{focus} is not among the newest edits</div>}
      {list.map((e) => (
        <AutoEditRow key={e.id} edit={e} focused={e.id === focus} />
      ))}
    </section>
  );
}

function AutoEditRow({ edit, focused }: { edit: AutoEdit; focused: boolean }) {
  return (
    <div id={focusId("auto-edit", edit.id)} className={focused ? `${BOX} ${FOCUS_RING}` : BOX}>
      <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
        <span className="font-mono">#{edit.id}</span>
        <span className={FAINT}>{edit.kind}</span>
        <span className="text-[var(--color-nucleus-accent)]">{edit.name}</span>
        <span className={FAINT}>suggestion #{edit.suggestion_id}</span>
        <span className={FAINT}>{edit.review_identified ? `reviewed by ${edit.reviewer}` : "review not identified"}</span>
        <span className={FAINT}>applied {edit.applied_at}</span>
        {edit.reverted_at && (
          <span className="text-[var(--color-status-warn)]">
            reverted {edit.reverted_at}
            {edit.revert_reason === "failure" ? " after a failed item" : ""}
          </span>
        )}
      </div>
    </div>
  );
}
