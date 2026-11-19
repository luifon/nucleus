import { useEffect, useRef, useState } from "react";
import CanvasFrame from "@/components/chat/CanvasFrame";
import {
  answerQuestion,
  approvePlan,
  cancelItem,
  releaseItem,
  retryItem,
  type WorkHiddenFinding,
  type WorkItem,
  type WorkQuestion,
  type WorkReplyResult,
} from "@/lib/api";
import {
  boardChoice,
  boardFor,
  type BoardStep,
  cancelStep,
  mergeStep,
  findingKindLabel,
  findingPlace,
  moveHighlight,
  questionStep,
  type BoardOption,
} from "@/lib/work";

// The decision board (ADR-036): at the bottom of the conversation, in
// place of the composer, while the item waits for the operator. The
// options come from code (`boardFor`), never from model text. It works like
// Claude Code's option prompts: the arrow keys move the highlight, Enter
// selects it, a tap or a click selects an option directly. "Cancel item"
// asks a second step; approve, release and retry run at once (the option
// names the version or the hold). A confirmation question the server asked
// after text typed on the page is a Yes / No step. After an action the page
// refreshes; a refusal shows the server's text here.

/** The routes the board calls; tests pass fakes. */
export interface BoardActions {
  approve: (id: number, version: number) => Promise<WorkItem>;
  release: (id: number, hold: string) => Promise<WorkItem>;
  retry: (id: number) => Promise<WorkItem>;
  cancel: (id: number) => Promise<WorkItem>;
  answer: (id: number, question: number, yes: boolean) => Promise<WorkReplyResult>;
}

const API_ACTIONS: BoardActions = {
  approve: approvePlan,
  release: releaseItem,
  retry: retryItem,
  cancel: cancelItem,
  answer: answerQuestion,
};

type Step = BoardStep;

/** What choosing an option does: the board's only handler (exported so a
 *  test without a DOM can check that each choice reaches its action or
 *  step). */
export function selectOption(
  o: BoardOption,
  h: {
    item: WorkItem;
    question: WorkQuestion | null;
    step: Step;
    actions: BoardActions;
    run: (fn: () => Promise<WorkItem>) => void | Promise<void>;
    setStep: (s: Step) => void;
    setError: (e: string | null) => void;
    onWrite: () => void;
    open: (href: string) => void;
  },
): void {
  const { item, question, actions, run } = h;
  const c = boardChoice(o, h.step, question !== null, item);
  switch (c.do) {
    case "approve":
      return void run(() => actions.approve(item.id, c.version));
    case "release":
      return void run(() => actions.release(item.id, c.hold));
    case "retry":
      return void run(() => actions.retry(item.id));
    case "cancel":
      return void run(() => actions.cancel(item.id));
    case "answer":
      if (question) return void run(async () => (await actions.answer(item.id, question.id, c.yes)).item);
      return;
    case "step":
      h.setError(null);
      return h.setStep(c.step);
    case "open":
      // Enter on the link option (a click follows the link itself).
      return h.open(c.href);
    case "write":
      return h.onWrite();
    case "none":
      return;
  }
}

export default function DecisionBoard({
  item,
  question,
  onWrite,
  onChange,
  actions = API_ACTIONS,
  initialStep = "options",
  autoFocus = true,
  findings = [],
}: {
  item: WorkItem;
  /** The page's open confirmation question: shown as a Yes / No step. */
  question: WorkQuestion | null;
  /** The hidden-content findings of a held item: listed above the options,
   *  so the operator sees what "Release" lets through. */
  findings?: readonly WorkHiddenFinding[];
  /** "Continue discussing" / "Write a message": show the composer. */
  onWrite: () => void;
  /** Receives the item an action returned; the page refetches. */
  onChange: (item: WorkItem) => void;
  actions?: BoardActions;
  /** The step shown first (tests). */
  initialStep?: Step;
  /** Focus the highlighted option when the board appears. */
  autoFocus?: boolean;
}) {
  const [step, setStep] = useState<Step>(initialStep);
  const [highlight, setHighlight] = useState(0);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const refs = useRef<(HTMLButtonElement | HTMLAnchorElement | null)[]>([]);
  const mounted = useRef(false);

  const board = boardFor(item);
  const view = question
    ? { kind: "confirm", key: `q${question.id}`, ...questionStep(item.id, question) }
    : step === "cancel"
      ? { kind: "confirm", key: "cancel", ...cancelStep(item.id) }
      : step === "merge"
        ? { kind: "confirm", key: "merge", ...mergeStep(item.id, item.plan_version) }
      : board.kind === "board"
        ? { kind: "decision", key: `b${board.title}`, title: board.title, options: board.options }
        : { kind: "decision", key: "none", title: "", options: [] as BoardOption[] };

  // A new step starts at its first option, with the focus on it (on the
  // first render only when `autoFocus`).
  useEffect(() => {
    setHighlight(0);
    if (mounted.current || autoFocus) refs.current[0]?.focus({ preventScroll: true });
    mounted.current = true;
  }, [view.key, autoFocus]);

  const run = async (fn: () => Promise<WorkItem>) => {
    setBusy(true);
    setError(null);
    try {
      const next = await fn();
      setStep("options");
      onChange(next);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const select = (o: BoardOption) => {
    if (busy) return;
    selectOption(o, { item, question, step, actions, run, setStep, setError, onWrite, open: (href) => window.open(href, "_blank", "noopener,noreferrer") });
  };

  const onKeyDown = (e: React.KeyboardEvent) => {
    if (e.key === "Enter") {
      e.preventDefault();
      const o = view.options[highlight];
      if (o) select(o);
      return;
    }
    if (e.key === "Escape" && (step === "cancel" || step === "merge") && !question) {
      e.preventDefault();
      setStep("options");
      return;
    }
    const next = moveHighlight(highlight, e.key, view.options.length);
    if (next === null) return;
    e.preventDefault();
    setHighlight(next);
    refs.current[next]?.focus({ preventScroll: true });
  };

  return (
    <div className="shrink-0 border-t border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-surface)] p-3" data-board={view.kind}>
      <CanvasFrame kind={view.kind} title={view.title}>
        {item.stage === "held" && findings.length > 0 && (step === "options" || question?.decision === "release") && (
          <ul aria-label="hidden content" className="mb-2 max-h-40 space-y-1 overflow-y-auto">
            {findings.map((f, i) => (
              <li key={i} className="rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-bg)] px-2 py-1 text-xs">
                <span className="text-[10px] text-[var(--color-nucleus-faint)]">
                  {findingPlace(f)} · <span className="text-[var(--color-status-warn)]">{findingKindLabel(f.kind)}</span>
                </span>
                <div className="whitespace-pre-wrap break-all font-mono text-[var(--color-nucleus-text)] [font-variant-ligatures:none]">{f.text}</div>
              </li>
            ))}
          </ul>
        )}
        <div role="listbox" aria-label={view.title} aria-busy={busy} onKeyDown={onKeyDown} className="flex flex-col gap-1">
          {view.options.map((o, i) => {
            const on = i === highlight;
            const tone =
              o.tone === "down"
                ? "text-[var(--color-status-down)]"
                : o.tone === "accent"
                  ? "text-[var(--color-nucleus-accent)]"
                  : "text-[var(--color-nucleus-text)]";
            const common = {
              role: "option",
              "aria-selected": on,
              tabIndex: on ? 0 : -1,
              "data-option": o.key,
              onMouseEnter: () => setHighlight(i),
              onFocus: () => setHighlight(i),
              className: [
                "flex min-h-[2.5rem] w-full items-baseline gap-2 rounded border px-2.5 py-2 text-left text-sm transition-colors focus:outline-none disabled:opacity-50",
                on
                  ? "border-[var(--color-nucleus-accent)] bg-[color-mix(in_srgb,var(--color-nucleus-accent)_10%,transparent)]"
                  : "border-transparent hover:border-[var(--color-nucleus-border)]",
              ].join(" "),
            };
            const content = (
              <>
                <span aria-hidden className="w-3 shrink-0 text-[var(--color-nucleus-accent)]">
                  {on ? "❯" : ""}
                </span>
                <span className="shrink-0 text-[var(--color-nucleus-faint)]">{i + 1}.</span>
                <span className="min-w-0 flex-1">
                  <span className={tone}>{o.label}</span>
                  {o.hint && <span className="ml-2 text-xs text-[var(--color-nucleus-faint)]">{o.hint}</span>}
                </span>
              </>
            );
            // A link option (the item's PR) is a real link: a tap or a
            // click opens it in a new tab; Enter opens it the same way.
            return o.href ? (
              <a
                key={o.key}
                ref={(el) => {
                  refs.current[i] = el;
                }}
                href={o.href}
                target="_blank"
                rel="noreferrer"
                {...common}
              >
                {content}
              </a>
            ) : (
              <button
                key={o.key}
                ref={(el) => {
                  refs.current[i] = el;
                }}
                type="button"
                disabled={busy}
                onClick={() => {
                  setHighlight(i);
                  select(o);
                }}
                {...common}
              >
                {content}
              </button>
            );
          })}
        </div>
        {error && (
          <div role="alert" className="mt-2 whitespace-pre-wrap break-words text-xs text-[var(--color-status-down)]">
            {error}
          </div>
        )}
        <div className="mt-2 hidden text-[10px] text-[var(--color-nucleus-faint)] md:block">
          {busy ? "working…" : "↑ ↓ to move · Enter to select"}
        </div>
        {busy && <div className="mt-2 text-[10px] text-[var(--color-nucleus-faint)] md:hidden">working…</div>}
      </CanvasFrame>
    </div>
  );
}
