// The operator gate on the page (ADR-040 §6; the dashboard's state-changing
// routes all require it): when an action is refused because this browser is
// not unlocked (HTTP 401), the page shows the existing unlock step
// (OperatorConfirm, in UnlockPanel) and, after the unlock, sends the action
// once more. Cancelling the unlock step gives the action's original error.
// An unlock lasts [approvals.dashboard] unlock_minutes (default 15); this
// module does not change it.

type Listener = (open: boolean) => void;

let waiting: Array<(unlocked: boolean) => void> = [];
const listeners = new Set<Listener>();

function notify() {
  const open = waiting.length > 0;
  for (const l of listeners) l(open);
}

/** Ask the operator to unlock this browser. Resolves true after the unlock,
 *  false when he cancels. Requests made while the step is open share it. */
export function requestUnlock(): Promise<boolean> {
  return new Promise((resolve) => {
    waiting.push(resolve);
    notify();
  });
}

/** The unlock step ended: `unlocked` true after an unlock, false on cancel. */
export function finishUnlock(unlocked: boolean): void {
  const w = waiting;
  waiting = [];
  for (const r of w) r(unlocked);
  notify();
}

/** Follow whether the unlock step is open. Returns the unsubscribe. */
export function subscribeUnlock(l: Listener): () => void {
  listeners.add(l);
  l(waiting.length > 0);
  return () => listeners.delete(l);
}

/** Whether a failed response means "unlock this browser first". */
export function isLocked(status: number): boolean {
  return status === 401;
}
