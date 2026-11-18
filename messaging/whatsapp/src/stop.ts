// A stop by the service manager is a normal end (found by the first install
// of the ADR-049 test instance: the systemd unit ended "failed (143)" on
// every `systemctl stop`). systemd and launchd stop the bot with SIGTERM;
// without a handler node dies from the signal, and npm, which runs the bot,
// then exits 143. With this handler the bot closes its connection and exits
// 0, and npm exits 0 too.

export interface StopLog {
  info(obj: object, msg: string): void;
  warn(obj: object, msg: string): void;
}

/** On SIGTERM or SIGINT (once): run `cleanup` (at most `timeoutMs`), then
 *  exit 0. A second signal while cleaning up exits at once. */
export function exitCleanlyOnStop(
  cleanup: () => void | Promise<void>,
  log: StopLog,
  timeoutMs = 5_000,
  proc: NodeJS.Process = process,
): void {
  let stopping = false;
  const onSignal = (signal: NodeJS.Signals) => {
    if (stopping) {
      proc.exit(0);
      return;
    }
    stopping = true;
    log.info({ signal }, "whatsapp: stop requested — closing and exiting");
    const timer = setTimeout(() => {
      log.warn({ timeoutMs }, "whatsapp: cleanup did not finish in time — exiting");
      proc.exit(0);
    }, timeoutMs);
    timer.unref();
    Promise.resolve()
      .then(cleanup)
      .catch((e) => log.warn({ err: (e as Error).message }, "whatsapp: cleanup at stop failed"))
      .finally(() => proc.exit(0));
  };
  proc.on("SIGTERM", onSignal);
  proc.on("SIGINT", onSignal);
}
