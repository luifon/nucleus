import { useEffect, useState } from "react";
import {
  acceptKnowledge,
  getKnowledge,
  listKnowledge,
  listProfiles,
  rejectKnowledge,
  type KnowledgeReview,
  type ProfileView,
} from "@/lib/api/agents";
import { useFetch } from "@/lib/hooks";
import { cost, count, kindCells, knowledgeSize, sortProfiles } from "@/lib/profiles";
import { FOCUS_RING, focusId, useScrollIntoView, type AgentsFocus } from "@/lib/focus";

// ADR-042 on the agents page: every profile (venue, engineer, area) with
// its track record, counted by the server from the stores, this month's
// review recommendation, and the pending knowledge suggestions. Accept needs
// ADR-040's operator confirmation: a browser unlocked on the operator access page
// (the unlock cookie covers every route). Otherwise the page shows the
// server's refusal.

const BOX =
  "rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-surface)] px-3 py-2 text-xs";
const FAINT = "text-[var(--color-nucleus-faint)]";
const BUTTON =
  "rounded border border-[var(--color-nucleus-border)] px-2 py-0.5 text-[11px] hover:text-[var(--color-nucleus-accent)] disabled:opacity-50";

export default function ProfilesSection({ focus }: { focus?: Pick<AgentsFocus, "knowledge" | "review"> }) {
  const profiles = useFetch(() => listProfiles());
  const knowledge = useFetch(() => listKnowledge());
  const refresh = () => {
    profiles.refetch();
    knowledge.refetch();
  };
  const pending = (knowledge.data ?? []).filter((k) => k.status === "pending");
  // ADR-046 links: the linked suggestion opens, the linked review's profile
  // is marked; either is scrolled to.
  const knowledgeFound = focus?.knowledge != null && pending.some((k) => k.id === focus.knowledge);
  const reviewFound = focus?.review != null && (profiles.data ?? []).some((v) => v.review?.id === focus.review);
  useScrollIntoView(
    knowledgeFound ? focusId("knowledge", focus!.knowledge!) : reviewFound ? focusId("review", focus!.review!) : null,
  );
  const notes: string[] = [];
  if (focus?.knowledge != null && knowledge.data && !knowledgeFound) {
    notes.push(`knowledge suggestion #${focus.knowledge} is not waiting for you any more`);
  }
  if (focus?.review != null && profiles.data && !reviewFound) {
    notes.push(`review item #${focus.review} is not the current review of any profile`);
  }

  return (
    <section className="space-y-3">
      <div className="flex items-baseline gap-2">
        <h2 className="text-sm text-[var(--color-nucleus-accent)]">┌── profiles</h2>
        <span className={`text-[11px] opacity-70 ${FAINT}`}>
          venue, engineer and area agents with their track record (ADR-042)
        </span>
      </div>
      {notes.map((n) => (
        <div key={n} className={`${BOX} ${FAINT}`}>
          {n}
        </div>
      ))}
      {profiles.error ? (
        <div className={`${BOX} text-[var(--color-status-down)]`}>{profiles.error}</div>
      ) : !profiles.data ? (
        <div className={`text-sm ${FAINT}`}>fetching…</div>
      ) : (
        <div className="space-y-2">
          {sortProfiles(profiles.data).map((v) => (
            <ProfileRow key={v.profile.name} view={v} focused={v.review != null && v.review.id === focus?.review} />
          ))}
        </div>
      )}
      {pending.length > 0 && (
        <div className="space-y-2">
          <h3 className={`text-xs ${FAINT}`}>knowledge suggestions waiting for you</h3>
          {pending.map((k) => (
            <KnowledgeItem
              key={k.id}
              id={k.id}
              title={`#${k.id} ${k.kind} for ${k.profile}: ${k.rationale}`}
              onDone={refresh}
              focused={k.id === focus?.knowledge}
            />
          ))}
        </div>
      )}
    </section>
  );
}

function ProfileRow({ view, focused }: { view: ProfileView; focused: boolean }) {
  const t = view.track;
  const p = view.profile;
  return (
    <div className={focused ? `${BOX} ${FOCUS_RING}` : BOX} id={view.review ? focusId("review", view.review.id) : undefined}>
      <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
        <span className="text-[var(--color-nucleus-accent)]">{p.name}</span>
        <span className={FAINT}>{p.kind}</span>
        {p.engineer?.github && <span className={FAINT}>{p.engineer.github}</span>}
        <span>sessions 30d {count(t.sessions_30d)}</span>
        <span>cost 30d {cost(t.cost_30d_usd)}</span>
        <span>last use {t.last_use ?? "–"}</span>
        {kindCells(t).map(([label, value]) => (
          <span key={label}>
            {label} {value}
          </span>
        ))}
        {p.kind !== "venue" && <span>knowledge {knowledgeSize(t)}</span>}
        {view.pending_knowledge !== null && <span>suggestion #{view.pending_knowledge} pending</span>}
      </div>
      {view.review && (
        <div className={`mt-1 ${FAINT}`}>
          review {view.review.month}: {view.review.recommendation} ({view.review.status}) — {view.review.reasons.join("; ")}
        </div>
      )}
      {t.not_counted.length > 0 && <div className={`mt-1 opacity-70 ${FAINT}`}>not counted: {t.not_counted.join("; ")}</div>}
    </div>
  );
}

function KnowledgeItem({ id, title, onDone, focused = false }: { id: number; title: string; onDone: () => void; focused?: boolean }) {
  const [open, setOpen] = useState(focused);
  const [review, setReview] = useState<KnowledgeReview | null>(null);
  const [reason, setReason] = useState("");
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);

  const load = async () => {
    try {
      setReview(await getKnowledge(id));
    } catch (e) {
      setMessage(String(e));
    }
  };
  // A linked suggestion opens with its review.
  useEffect(() => {
    if (focused) {
      setOpen(true);
      void load();
    }
  }, [focused, id]);
  const toggle = async () => {
    setOpen(!open);
    if (!open && !review) await load();
  };
  const act = async (f: () => Promise<unknown>, done: string) => {
    setBusy(true);
    try {
      await f();
      setMessage(done);
      onDone();
    } catch (e) {
      setMessage(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className={focused ? `${BOX} ${FOCUS_RING}` : BOX} id={focusId("knowledge", id)}>
      <button onClick={toggle} className="text-left hover:text-[var(--color-nucleus-accent)]">
        {open ? "▾" : "▸"} {title}
      </button>
      {open && review && (
        <div className="mt-2 space-y-2">
          <div className={FAINT}>
            {review.draft_chars} of {review.limit_chars} characters
            {review.accept_blockers.length > 0 && ` · accept is refused: ${review.accept_blockers.join("; ")}`}
          </div>
          <div className="grid grid-cols-1 gap-2 md:grid-cols-2">
            <pre className="max-h-80 overflow-auto whitespace-pre-wrap">{review.live || "(no knowledge file yet)"}</pre>
            <pre className="max-h-80 overflow-auto whitespace-pre-wrap">{review.suggestion.draft}</pre>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <button
              disabled={busy}
              className={BUTTON}
              onClick={() => act(() => acceptKnowledge(id, review.draft_hash), "accepted")}
            >
              accept
            </button>
            <input
              value={reason}
              onChange={(e) => setReason(e.target.value)}
              placeholder="reason (optional)"
              className="rounded border border-[var(--color-nucleus-border)] bg-transparent px-2 py-0.5 text-[11px]"
            />
            <button
              disabled={busy}
              className={BUTTON}
              onClick={() => act(() => rejectKnowledge(id, reason.trim() || null), "rejected")}
            >
              reject
            </button>
          </div>
        </div>
      )}
      {message && <div className={`mt-1 ${FAINT}`}>{message}</div>}
    </div>
  );
}
