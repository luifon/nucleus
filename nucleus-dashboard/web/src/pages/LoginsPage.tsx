import { useEffect, useRef, useState } from "react";
import { useSearchParams } from "react-router-dom";
import { KeyRound, Lock, MonitorPlay, RefreshCw, Unlock } from "lucide-react";
import PageShell from "@/components/PageShell";
import OperatorConfirm from "@/components/OperatorConfirm";
import { useFetch, usePollWhile, usePolling } from "@/lib/hooks";
import {
  ApiError,
  getBrokerState,
  getLiveFrame,
  getUnlockStatus,
  listLoginSteps,
  lockBroker,
  sendLiveInput,
  unlockBroker,
  type BrokerView,
  type LiveFrame,
  type LiveInputEvent,
  type LoginStep,
} from "@/lib/api";
import { keyEvent, MAX_EVENTS, modifiers, mouseButton, remaining, textEvents, toPage } from "@/lib/liveView";

// The login broker (ADR-045 §4, §6): its state, the lock, the live view of a
// login that waits at a step only the operator can do, and (only when the
// broker allows it, off by default) the unlock with the operational
// account's master password. The lock and the live view are offered only by
// a dashboard that runs as its own OS user, reached from another device
// through the tailnet proxy; the workspace user's dashboard shows the state
// and says to unlock in a terminal. Everything but the state needs this
// browser's operator confirmation (ADR-040 §6).

const STATE_POLL_MS = 10_000;
const STEPS_POLL_MS = 5_000;

const muted = "text-[var(--color-nucleus-faint)]";
const box = "rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-surface)]";
const button =
  "rounded border border-[var(--color-nucleus-border)] px-2.5 py-1 text-xs hover:text-[var(--color-nucleus-accent)] disabled:opacity-50";
const warn = "text-[var(--color-status-warn)]";
const down = "text-[var(--color-status-down)]";

const errorText = (e: unknown) => (e instanceof ApiError ? e.message : String(e));

export default function LoginsPage() {
  const [params] = useSearchParams();
  const state = usePolling((signal?: AbortSignal) => getBrokerState(signal), STATE_POLL_MS);
  const confirm = useFetch((signal) => getUnlockStatus(signal));
  const confirmed = confirm.data?.unlocked ?? false;
  // The broker accepts this dashboard (its own OS user) for the live view.
  const accepted = state.data?.dashboard ?? false;
  const live = confirmed && accepted;
  const steps = useFetch(
    (signal) => (live ? listLoginSteps(signal) : Promise.resolve([] as LoginStep[])),
    [live],
  );
  usePollWhile(steps.refetch, live, STEPS_POLL_MS);
  const [open, setOpen] = useState<string | null>(params.get("step"));
  const refresh = () => {
    state.refetch();
    confirm.refetch();
    steps.refetch();
  };

  return (
    <PageShell
      title={
        <>
          logins <span className={muted}>/ login broker</span>
        </>
      }
      subtitle="The machine's login broker: unlock it with the operational account's master password, and finish logins that wait at a second step."
      actions={
        <button className={`${button} flex items-center gap-1.5`} onClick={refresh}>
          <RefreshCw size={12} strokeWidth={1.75} /> refresh
        </button>
      }
    >
      <OperatorConfirm
        status={confirm.data}
        onChange={refresh}
        action="unlock or lock the broker or use the live login view"
        elsewhere="Give approval decisions on WhatsApp. To unlock the broker, run nucleus broker unlock in your terminal."
      />
      <BrokerPanel view={state.data} error={state.error} confirmed={confirmed} onChange={refresh} />
      <h2 className="mt-6 mb-2 flex items-center gap-2 text-sm">
        <MonitorPlay size={14} strokeWidth={1.75} /> logins waiting for you
      </h2>
      {!accepted && (
        <div className={`text-xs ${muted}`}>
          The live view is offered only by the logins dashboard that runs as its own OS user, opened from another device.
        </div>
      )}
      {accepted && !confirmed && (
        <div className={`text-xs ${muted}`}>Confirm this browser above to see the logins that wait for you.</div>
      )}
      {live && steps.error && <div className={`text-xs ${down}`}>{steps.error}</div>}
      {live && steps.data && steps.data.length === 0 && <div className={`text-xs ${muted}`}>no login waits at a second step</div>}
      <ul className="flex flex-col gap-2">
        {(steps.data ?? []).map((s) => (
          <li key={s.id} className={box}>
            <button
              className="flex w-full flex-wrap items-center gap-x-3 gap-y-1 px-3 py-2 text-left text-sm"
              onClick={() => setOpen(open === s.id ? null : s.id)}
            >
              <KeyRound size={14} strokeWidth={1.75} />
              <span className="font-mono">{s.reference}</span>
              <span className={muted}>waiting {remaining(s.age_secs)}</span>
              <span className={`ml-auto ${muted}`}>ends in {remaining(s.expires_in_secs)}</span>
            </button>
            {open === s.id && live && (
              <LiveView
                step={s.id}
                onEnded={() => {
                  setOpen(null);
                  refresh();
                }}
              />
            )}
          </li>
        ))}
      </ul>
    </PageShell>
  );
}

function BrokerPanel({
  view,
  error,
  confirmed,
  onChange,
}: {
  view: BrokerView | null;
  error: string | null;
  confirmed: boolean;
  onChange: () => void;
}) {
  // The master password stays in the input element only (not in React
  // state); it is read once when sent, and the field is cleared first.
  const master = useRef<HTMLInputElement>(null);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  if (error && !view) return <div className={`text-sm ${down}`}>{error}</div>;
  if (!view) return <div className={`text-sm ${muted}`}>fetching…</div>;
  if (!view.available) {
    return <div className={`${box} px-3 py-2 text-xs ${muted}`}>The login broker is not reachable: {view.reason}</div>;
  }
  const submit = async () => {
    const input = master.current;
    if (!input || !input.value) return;
    const value = input.value;
    input.value = "";
    setBusy(true);
    setMessage(null);
    try {
      await unlockBroker(value);
      onChange();
    } catch (e) {
      setMessage(errorText(e));
      onChange();
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className={`${box} flex flex-col gap-2 px-3 py-2 text-xs`}>
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
        {view.unlocked ? <Unlock size={14} strokeWidth={1.75} /> : <Lock size={14} strokeWidth={1.75} />}
        <span className={view.unlocked ? "" : warn}>{view.unlocked ? "unlocked" : "locked"}</span>
        <span className={view.store_reachable ? muted : down}>
          secret store {view.store_reachable ? "reachable" : "unreachable"}
        </span>
        {!view.unlocked && view.waiting > 0 && <span className={warn}>{view.waiting} requests waiting</span>}
        {view.failed_in_episode > 0 && <span className={down}>{view.failed_in_episode} failed unlocks since it was locked</span>}
        {view.unlock_blocked_secs > 0 && <span className={down}>unlock blocked for {view.unlock_blocked_secs} s</span>}
      </div>
      {!view.dashboard_unlock && !view.unlocked && (
        <div className={muted}>
          Unlock it in a terminal of your own account on this machine (or over ssh): nucleus broker unlock.
          {view.dashboard ? " The dashboard unlock is off." : ""}
        </div>
      )}
      {!view.dashboard && view.unlocked && (
        <div className={muted}>Lock it in a terminal of your own account: nucleus broker lock.</div>
      )}
      {view.dashboard_unlock && !view.unlocked && (
        <div
          className="flex flex-wrap items-center gap-2"
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              void submit();
            }
          }}
        >
          {/* A text field drawn as dots: the browser offers no password save
              (review L3), which it would for a password field. */}
          <input
            ref={master}
            type="text"
            name="nucleus-broker-master"
            autoComplete="off"
            autoCorrect="off"
            autoCapitalize="off"
            spellCheck={false}
            style={{ WebkitTextSecurity: "disc" } as React.CSSProperties}
            data-1p-ignore
            data-lpignore="true"
            disabled={!confirmed || busy}
            aria-label="operational account master password"
            placeholder="master password"
            className="w-64 rounded border border-[var(--color-nucleus-border)] bg-transparent px-2 py-1 font-mono"
          />
          <button className={button} disabled={!confirmed || busy} onClick={() => void submit()}>
            unlock broker
          </button>
          {!confirmed && <span className={muted}>confirm this browser above first</span>}
        </div>
      )}
      {view.dashboard && view.unlocked && (
        <div className="flex items-center gap-2">
          <button
            className={button}
            disabled={!confirmed || busy}
            onClick={async () => {
              setBusy(true);
              setMessage(null);
              try {
                await lockBroker();
              } catch (e) {
                setMessage(errorText(e));
              } finally {
                setBusy(false);
                onChange();
              }
            }}
          >
            lock broker
          </button>
          <span className={muted}>A lock forgets the account key and ends every login waiting here.</span>
        </div>
      )}
      {message && <div className={down}>{message}</div>}
    </div>
  );
}

/** The screencast of one waiting login's page, and the operator's input to
 *  it. Frames are long-polled; input is queued and sent in order. */
function LiveView({ step, onEnded }: { step: string; onEnded: () => void }) {
  const [frame, setFrame] = useState<LiveFrame | null>(null);
  const [error, setError] = useState<string | null>(null);
  const img = useRef<HTMLImageElement>(null);
  const queue = useRef<LiveInputEvent[]>([]);
  const sending = useRef(false);
  const endedRef = useRef(onEnded);
  endedRef.current = onEnded;

  useEffect(() => {
    let stop = false;
    const ctrl = new AbortController();
    let after = 0;
    (async () => {
      while (!stop) {
        try {
          const r = await getLiveFrame(step, after, ctrl.signal);
          if (r.frame) {
            after = r.frame.seq;
            setFrame(r.frame);
          }
          setError(null);
        } catch (e) {
          if (stop || (e as Error)?.name === "AbortError") return;
          if (e instanceof ApiError && e.status === 410) {
            endedRef.current();
            return;
          }
          setError(errorText(e));
          await new Promise((res) => setTimeout(res, 2000));
        }
      }
    })();
    return () => {
      stop = true;
      ctrl.abort();
    };
  }, [step]);

  const flush = async () => {
    if (sending.current) return;
    sending.current = true;
    try {
      while (queue.current.length > 0) {
        const batch = queue.current.splice(0, MAX_EVENTS);
        await sendLiveInput(step, { events: batch });
      }
    } catch (e) {
      queue.current = [];
      // 410: the step ended, or the page moved on and input is closed.
      if (e instanceof ApiError && e.status === 410) {
        endedRef.current();
        return;
      }
      setError(errorText(e));
    } finally {
      sending.current = false;
    }
  };
  const push = (events: LiveInputEvent[]) => {
    if (events.length === 0) return;
    queue.current.push(...events);
    void flush();
  };
  const at = (clientX: number, clientY: number) => {
    const el = img.current;
    if (!el || !frame) return null;
    const r = el.getBoundingClientRect();
    return toPage(clientX, clientY, { left: r.left, top: r.top, width: r.width, height: r.height }, frame);
  };
  const mouse = (action: "down" | "up" | "move", e: React.MouseEvent) => {
    const p = at(e.clientX, e.clientY);
    const b = mouseButton(e.button);
    if (!p) return;
    if (action === "move" && e.buttons === 0) return;
    push([
      {
        kind: "mouse",
        action,
        x: p.x,
        y: p.y,
        button: action === "move" ? "none" : b,
        clicks: action === "move" ? 0 : Math.min(3, Math.max(1, e.detail)),
        delta_x: 0,
        delta_y: 0,
        modifiers: modifiers(e),
      },
    ]);
  };

  return (
    <div className="border-t border-[var(--color-nucleus-border)] px-3 py-3">
      <div className={`mb-2 text-xs ${muted}`}>
        The login page in the broker's own browser. Click into it and type: your clicks and keys go to this page only. It
        closes by itself when the page moves past the login.
      </div>
      {error && <div className={`mb-2 text-xs ${down}`}>{error}</div>}
      {!frame && <div className={`text-xs ${muted}`}>waiting for the page…</div>}
      {frame && (
        <div
          tabIndex={0}
          className="outline-none focus:ring-1 focus:ring-[var(--color-nucleus-accent)]"
          onKeyDown={(e) => {
            if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "v") return; // paste below
            e.preventDefault();
            const ev = keyEvent(e, "down");
            if (ev) push([ev]);
          }}
          onKeyUp={(e) => {
            e.preventDefault();
            const ev = keyEvent(e, "up");
            if (ev) push([ev]);
          }}
          onPaste={(e) => {
            e.preventDefault();
            push(textEvents(e.clipboardData.getData("text")));
          }}
        >
          <img
            ref={img}
            alt="the login page"
            draggable={false}
            src={`data:image/jpeg;base64,${frame.jpeg}`}
            className="max-h-[70vh] w-full select-none object-contain"
            onMouseDown={(e) => {
              e.preventDefault();
              (e.currentTarget.parentElement as HTMLElement | null)?.focus();
              mouse("down", e);
            }}
            onMouseUp={(e) => mouse("up", e)}
            onMouseMove={(e) => mouse("move", e)}
            onContextMenu={(e) => e.preventDefault()}
            onWheel={(e) => {
              const p = at(e.clientX, e.clientY);
              if (!p) return;
              const clamp = (v: number) => Math.max(-2000, Math.min(2000, v));
              push([
                {
                  kind: "mouse",
                  action: "wheel",
                  x: p.x,
                  y: p.y,
                  button: "none",
                  clicks: 0,
                  delta_x: clamp(e.deltaX),
                  delta_y: clamp(e.deltaY),
                  modifiers: modifiers(e),
                },
              ]);
            }}
          />
        </div>
      )}
    </div>
  );
}
