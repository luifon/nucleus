import { useEffect, useState } from "react";
import { useSearchParams } from "react-router-dom";
import { RefreshCw, ShieldCheck, Lock, Unlock } from "lucide-react";
import PageShell from "@/components/PageShell";
import { useFetch, usePollWhile } from "@/lib/hooks";
import {
  ApiError,
  decideApproval,
  getApproval,
  getUnlockStatus,
  listApprovals,
  lockBrowser,
  unlockBrowser,
  type ApprovalRequest,
  type UnlockStatus,
} from "@/lib/api";
import { KIND_LABEL, identityView, isOpen, linkedRequest, timeLeft } from "@/lib/approvals";

// "Ask me first" approvals (ADR-040). Reading needs nothing beyond the
// tailnet (ADR-015); Allow and Deny need this browser's unlock, a fresh
// TOTP confirmation that lasts [approvals.dashboard] unlock_minutes
// (ADR-040 §6). The list refreshes every POLL_MS while requests are open.
const POLL_MS = 10_000;

const muted = "text-[var(--color-nucleus-faint)]";
const box = "rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-surface)]";
const button =
  "rounded border border-[var(--color-nucleus-border)] px-2.5 py-1 text-xs hover:text-[var(--color-nucleus-accent)] disabled:opacity-50";

export default function ApprovalsPage() {
  const [all, setAll] = useState(false);
  const [params] = useSearchParams();
  const list = useFetch((signal) => listApprovals(all, signal), [all]);
  const unlock = useFetch((signal) => getUnlockStatus(signal));
  const requests = list.data?.requests ?? [];
  const [selected, setSelected] = useState<number | null>(null);
  const linked = linkedRequest(params.get("request"), requests);
  useEffect(() => {
    if (linked !== null) setSelected(linked);
  }, [linked]);
  usePollWhile(list.refetch, (list.data?.open ?? 0) > 0, POLL_MS);
  const now = Date.now();

  return (
    <PageShell
      title={
        <>
          approvals <span className={muted}>/ ask me first</span>
        </>
      }
      subtitle="Actions sessions are holding until you answer: email, bulk mail moves, calendar invites, form submissions, git push and escalated deletes."
      actions={
        <>
          <button className={button} onClick={() => setAll((v) => !v)}>
            {all ? "open only" : "show all"}
          </button>
          <button
            className={`${button} flex items-center gap-1.5`}
            onClick={() => {
              list.refetch();
              unlock.refetch();
            }}
          >
            <RefreshCw size={12} strokeWidth={1.75} /> refresh
          </button>
        </>
      }
    >
      <UnlockPanel status={unlock.data} onChange={unlock.refetch} />
      {list.error && !list.data && <div className="text-sm text-[var(--color-status-down)]">{list.error}</div>}
      {!list.data && !list.error && <div className={`text-sm ${muted}`}>fetching…</div>}
      {list.data && requests.length === 0 && (
        <div className={`flex items-center gap-2 text-sm ${muted}`}>
          <ShieldCheck size={16} strokeWidth={1.5} /> {all ? "no requests recorded yet" : "nothing waits for your answer"}
        </div>
      )}
      <ul className="flex flex-col gap-2">
        {requests.map((r) => (
          <li key={r.id} className={box}>
            <button
              className="flex w-full flex-wrap items-center gap-x-3 gap-y-1 px-3 py-2 text-left text-sm"
              onClick={() => setSelected(selected === r.id ? null : r.id)}
            >
              <span className="font-mono">#{r.id}</span>
              <span className={isOpen(r) ? "text-[var(--color-status-warn)]" : muted}>{r.state}</span>
              <span>{KIND_LABEL[r.kind] ?? r.kind}</span>
              <span className={muted}>
                {r.agent} · {r.route}
              </span>
              <span className="min-w-0 flex-1 truncate">{r.what}</span>
              {isOpen(r) && timeLeft(r.expires_at, now) && <span className={muted}>{timeLeft(r.expires_at, now)}</span>}
            </button>
            {selected === r.id && (
              <RequestDetail
                id={r.id}
                unlocked={unlock.data?.unlocked ?? false}
                onDecided={() => {
                  list.refetch();
                  unlock.refetch();
                }}
              />
            )}
          </li>
        ))}
      </ul>
    </PageShell>
  );
}

function UnlockPanel({ status, onChange }: { status: UnlockStatus | null; onChange: () => void }) {
  const [code, setCode] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  if (!status) return null;
  if (!status.method) {
    return (
      <div className={`${box} mb-5 flex items-start gap-2 px-3 py-2 text-xs ${muted}`}>
        <Lock size={14} strokeWidth={1.75} className="mt-0.5 shrink-0" />
        <span>Allow and Deny are unavailable on this dashboard: {status.reason}. Answer on WhatsApp or in a terminal.</span>
      </div>
    );
  }
  if (status.unlocked) {
    return (
      <div className={`${box} mb-5 flex items-center gap-2 px-3 py-2 text-xs ${muted}`}>
        <Unlock size={14} strokeWidth={1.75} />
        <span>
          This browser can approve for {Math.ceil((status.remaining_secs ?? 0) / 60)} more minutes.
        </span>
        <button
          className={`${button} ml-auto`}
          onClick={async () => {
            await lockBrowser().catch(() => undefined);
            onChange();
          }}
        >
          lock now
        </button>
      </div>
    );
  }
  return (
    <form
      className={`${box} mb-5 flex flex-wrap items-center gap-2 px-3 py-2 text-xs`}
      onSubmit={async (e) => {
        e.preventDefault();
        setBusy(true);
        setError(null);
        try {
          await unlockBrowser(code.trim());
          setCode("");
          onChange();
        } catch (err) {
          setError(err instanceof ApiError ? err.message : String(err));
        } finally {
          setBusy(false);
        }
      }}
    >
      <Lock size={14} strokeWidth={1.75} />
      <span className={muted}>To allow or deny, confirm with your authenticator code (unlocks this browser for {status.unlock_minutes} min):</span>
      <input
        inputMode="numeric"
        autoComplete="one-time-code"
        maxLength={6}
        value={code}
        onChange={(e) => setCode(e.target.value)}
        className="w-24 rounded border border-[var(--color-nucleus-border)] bg-transparent px-2 py-1 font-mono"
        aria-label="authenticator code"
      />
      <button className={button} disabled={busy || code.trim().length !== 6}>
        unlock
      </button>
      {error && <span className="w-full text-[var(--color-status-down)]">{error}</span>}
    </form>
  );
}

function RequestDetail({ id, unlocked, onDecided }: { id: number; unlocked: boolean; onDecided: () => void }) {
  // Read again on unlock: without it the server hides the request's contents.
  const detail = useFetch((signal) => getApproval(id, signal), [id, unlocked]);
  const [saveRule, setSaveRule] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  if (!detail.data) return <div className={`px-3 pb-3 text-xs ${muted}`}>{detail.error ?? "fetching…"}</div>;
  const r: ApprovalRequest = detail.data.request;
  const v = identityView(r.identity_json);
  const decide = async (allow: boolean) => {
    setBusy(true);
    setError(null);
    try {
      await decideApproval({ id: r.id, allow, action_hash: r.action_hash, save_rule: allow && saveRule });
      detail.refetch();
      onDecided();
    } catch (err) {
      setError(err instanceof ApiError ? err.message : String(err));
      onDecided();
    } finally {
      setBusy(false);
    }
  };
  if (detail.data.redacted) {
    return (
      <div className={`border-t border-[var(--color-nucleus-border)] px-3 py-3 text-xs ${muted}`}>
        {r.what} · {r.agent} · {r.state}. Unlock this browser above to see the recipients, the command and the files
        (they are the operator&apos;s data).
      </div>
    );
  }
  return (
    <div className="border-t border-[var(--color-nucleus-border)] px-3 py-3 text-xs">
      <dl className="grid grid-cols-[max-content_1fr] gap-x-3 gap-y-1">
        <dt className={muted}>tool</dt>
        <dd className="font-mono break-all">{r.tool}</dd>
        <dt className={muted}>working folder</dt>
        <dd className="font-mono break-all">{r.cwd}</dd>
        <dt className={muted}>session</dt>
        <dd className="font-mono break-all">{r.session_id || "—"}</dd>
        {v.site && (
          <>
            <dt className={muted}>site</dt>
            <dd className="font-mono break-all">{v.site}</dd>
          </>
        )}
        <dt className={muted}>destinations</dt>
        <dd className="font-mono break-all">{v.destinations.length ? v.destinations.join(", ") : "—"}</dd>
        {v.payload.length > 0 && (
          <>
            <dt className={muted}>payload</dt>
            <dd className="font-mono break-all">
              {v.payload.map((p) => (
                <div key={p.label + p.sha256}>
                  {p.label} <span className={muted}>{p.sha256.slice(0, 16)}</span>
                </div>
              ))}
            </dd>
          </>
        )}
        {v.notes.length > 0 && (
          <>
            <dt className={muted}>notes</dt>
            <dd>{v.notes.join("; ")}</dd>
          </>
        )}
        <dt className={muted}>action hash</dt>
        <dd className="font-mono break-all">{r.action_hash}</dd>
      </dl>
      <pre className="mt-2 max-h-64 overflow-auto whitespace-pre-wrap break-all rounded bg-black/20 p-2 font-mono">{v.input}</pre>
      {r.manifest_json && (
        <details className="mt-2">
          <summary className={muted}>what the delete removes ({safeLength(r.manifest_json)} items)</summary>
          <pre className="max-h-64 overflow-auto whitespace-pre-wrap break-all font-mono">{prettyManifest(r.manifest_json)}</pre>
        </details>
      )}
      {isOpen(r) ? (
        <div className="mt-3 flex flex-wrap items-center gap-2">
          <button className={button} disabled={busy || !unlocked} onClick={() => decide(true)}>
            allow once
          </button>
          <button className={button} disabled={busy || !unlocked} onClick={() => decide(false)}>
            deny
          </button>
          {detail.data.can_save_rule && (
            <label className={`flex items-center gap-1 ${muted}`}>
              <input type="checkbox" checked={saveRule} onChange={(e) => setSaveRule(e.target.checked)} />
              always allow {r.automation ?? r.agent} on this site
            </label>
          )}
          {!unlocked && <span className={muted}>unlock this browser above first</span>}
        </div>
      ) : (
        <div className={`mt-3 ${muted}`}>
          {r.state}
          {r.decided_via ? ` via ${r.decided_via}` : ""}
          {r.close_reason ? ` — ${r.close_reason}` : ""}
        </div>
      )}
      {error && <div className="mt-2 text-[var(--color-status-down)]">{error}</div>}
      {detail.data.events.length > 0 && (
        <ul className={`mt-3 ${muted}`}>
          {detail.data.events.map((e) => (
            <li key={e.id}>
              {e.at} · {e.kind} · {e.detail}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function safeLength(json: string): number {
  try {
    const v = JSON.parse(json);
    return Array.isArray(v) ? v.length : 0;
  } catch {
    return 0;
  }
}

function prettyManifest(json: string): string {
  try {
    const v = JSON.parse(json);
    return Array.isArray(v) ? v.join("\n") : json;
  } catch {
    return json;
  }
}
