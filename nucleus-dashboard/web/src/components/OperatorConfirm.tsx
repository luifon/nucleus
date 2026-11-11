import { useState } from "react";
import { Lock, Unlock } from "lucide-react";
import { ApiError, lockBrowser, unlockBrowser, type UnlockStatus } from "@/lib/api";

// The operator confirmation of ADR-040 §6: one TOTP code unlocks this
// browser for [approvals.dashboard] unlock_minutes, for every covered
// action (approvals, the login broker, the live login view). The unlock is
// an HttpOnly cookie the page never sees.

const muted = "text-[var(--color-nucleus-faint)]";
const box = "rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-surface)]";
const button =
  "rounded border border-[var(--color-nucleus-border)] px-2.5 py-1 text-xs hover:text-[var(--color-nucleus-accent)] disabled:opacity-50";

export default function OperatorConfirm({
  status,
  onChange,
  action,
  elsewhere,
}: {
  status: UnlockStatus | null;
  onChange: () => void;
  /** What the confirmation allows, e.g. "allow or deny". */
  action: string;
  /** Where to act without it, e.g. "Answer on WhatsApp or in a terminal." */
  elsewhere: string;
}) {
  const [code, setCode] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  if (!status) return null;
  if (!status.method) {
    return (
      <div className={`${box} mb-5 flex items-start gap-2 px-3 py-2 text-xs ${muted}`}>
        <Lock size={14} strokeWidth={1.75} className="mt-0.5 shrink-0" />
        <span>
          This dashboard cannot confirm you, so you cannot {action} here: {status.reason}. {elsewhere}
        </span>
      </div>
    );
  }
  if (status.unlocked) {
    return (
      <div className={`${box} mb-5 flex items-center gap-2 px-3 py-2 text-xs ${muted}`}>
        <Unlock size={14} strokeWidth={1.75} />
        <span>This browser is confirmed for {Math.ceil((status.remaining_secs ?? 0) / 60)} more minutes.</span>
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
      <span className={muted}>
        To {action}, confirm with your authenticator code (unlocks this browser for {status.unlock_minutes} min):
      </span>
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
