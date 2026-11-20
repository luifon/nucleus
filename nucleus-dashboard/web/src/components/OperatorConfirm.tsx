import { useState } from "react";
import { KeyRound, Lock, Unlock } from "lucide-react";
import {
  ApiError,
  lockAllDevices,
  lockBrowser,
  passkeyCreationOptions,
  passkeyRegister,
  passkeyRequestOptions,
  passkeyUnlock,
  unlockBrowser,
  type UnlockStatus,
} from "@/lib/api";
import * as passkey from "@/lib/passkey";

// The operator confirmation of ADR-040 §6: one TOTP code or one passkey
// (WebAuthn: Touch ID, Face ID, a security key) unlocks this browser for
// [approvals.dashboard] unlock_minutes, for every covered action
// (approvals, the login broker, the live login view). The unlock is an
// HttpOnly cookie the page never sees. A passkey is registered here with a
// one-time code from `nucleus approvals passkey-enroll` in a terminal.

const errorText = (err: unknown) => (err instanceof ApiError || err instanceof Error ? err.message : String(err));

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
  const methods = status.methods ?? (status.method ? [status.method] : []);
  const totp = methods.includes("totp");
  const usePasskey = methods.includes("passkey") && passkey.passkeysSupported();
  if (!status.method && !status.passkey_registration) {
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
        <button
          className={button}
          title="End every device's reading of the dashboard; each device unlocks again"
          onClick={async () => {
            await lockAllDevices().catch(() => undefined);
            onChange();
          }}
        >
          lock all devices
        </button>
      </div>
    );
  }
  const run = async (f: () => Promise<unknown>) => {
    setBusy(true);
    setError(null);
    try {
      await f();
      onChange();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className={`${box} mb-5 flex flex-col gap-2 px-3 py-2 text-xs`}>
      {status.method ? (
        <form
          className="flex flex-wrap items-center gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            void run(async () => {
              await unlockBrowser(code.trim());
              setCode("");
            });
          }}
        >
          <Lock size={14} strokeWidth={1.75} />
          <span className={muted}>
            To {action}, confirm with {[totp && "your authenticator code", usePasskey && "a passkey"].filter(Boolean).join(" or ")}{" "}
            (unlocks this browser for {status.unlock_minutes} min):
          </span>
          {totp && (
            <>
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
            </>
          )}
          {usePasskey && (
            <button
              type="button"
              className={`${button} flex items-center gap-1`}
              disabled={busy}
              onClick={() => void run(async () => passkeyUnlock(await passkey.assert(await passkeyRequestOptions())))}
            >
              <KeyRound size={12} strokeWidth={1.75} /> use passkey
            </button>
          )}
        </form>
      ) : (
        <span className={muted}>
          You cannot {action} here yet: {status.reason}. {elsewhere}
        </span>
      )}
      {status.passkey_registration && passkey.passkeysSupported() && <RegisterPasskey onDone={onChange} />}
      {error && <span className="w-full text-[var(--color-status-down)]">{error}</span>}
    </div>
  );
}

/** Register a passkey with the terminal's one-time enrollment code. */
function RegisterPasskey({ onDone }: { onDone: () => void }) {
  const [open, setOpen] = useState(false);
  const [code, setCode] = useState("");
  const [label, setLabel] = useState("");
  const [message, setMessage] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  if (!open) {
    return (
      <button type="button" className={`${muted} self-start hover:text-[var(--color-nucleus-accent)]`} onClick={() => setOpen(true)}>
        ▸ register a passkey
      </button>
    );
  }
  return (
    <form
      className="flex flex-wrap items-center gap-2"
      onSubmit={async (e) => {
        e.preventDefault();
        setBusy(true);
        setMessage(null);
        try {
          const enrollment = code.trim();
          const credential = await passkey.create(await passkeyCreationOptions(enrollment));
          const r = await passkeyRegister({ code: enrollment, label: label.trim(), credential });
          setMessage(`passkey "${r.label}" registered; use it to confirm`);
          setCode("");
          onDone();
        } catch (err) {
          setMessage(errorText(err));
        } finally {
          setBusy(false);
        }
      }}
    >
      <KeyRound size={14} strokeWidth={1.75} />
      <span className={muted}>Enrollment code from `nucleus approvals passkey-enroll`:</span>
      <input
        value={code}
        onChange={(e) => setCode(e.target.value)}
        className="w-48 rounded border border-[var(--color-nucleus-border)] bg-transparent px-2 py-1 font-mono"
        aria-label="enrollment code"
        autoComplete="off"
      />
      <input
        value={label}
        onChange={(e) => setLabel(e.target.value)}
        placeholder="name, e.g. laptop"
        maxLength={40}
        className="w-36 rounded border border-[var(--color-nucleus-border)] bg-transparent px-2 py-1"
        aria-label="passkey name"
      />
      <button className={button} disabled={busy || code.trim().length < 8}>
        register
      </button>
      {message && <span className={`w-full ${muted}`}>{message}</span>}
    </form>
  );
}
