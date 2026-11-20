import { useEffect, useState } from "react";
import OperatorConfirm from "@/components/OperatorConfirm";
import { getUnlockStatus, type UnlockStatus } from "@/lib/api";
import { finishUnlock, subscribeUnlock } from "@/lib/gate";

// The unlock step for an action that the operator gate refused (`lib/gate.ts`):
// the existing confirmation (OperatorConfirm) in a panel over the page. After
// the unlock the action is sent again; "cancel" gives the action its error.
export default function UnlockPanel() {
  const [open, setOpen] = useState(false);
  const [status, setStatus] = useState<UnlockStatus | null>(null);
  useEffect(() => subscribeUnlock(setOpen), []);
  const refresh = async () => {
    const s = await getUnlockStatus().catch(() => null);
    setStatus(s);
    if (s?.unlocked) finishUnlock(true);
  };
  useEffect(() => {
    if (open) void refresh();
  }, [open]);
  if (!open) return null;
  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 px-4" data-unlock-panel>
      <div className="w-full max-w-xl rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-bg)] p-3">
        <OperatorConfirm status={status} onChange={() => void refresh()} action="do this" elsewhere="Decide on WhatsApp or in a terminal." />
        <button
          className="rounded border border-[var(--color-nucleus-border)] px-2.5 py-1 text-xs hover:text-[var(--color-nucleus-accent)]"
          onClick={() => finishUnlock(false)}
        >
          cancel
        </button>
      </div>
    </div>
  );
}
