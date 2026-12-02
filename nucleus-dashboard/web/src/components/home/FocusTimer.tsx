import { useEffect, useState } from "react";
import { clock, PHASE_NAME, pause, remaining, reset, restore, skip, start, tick, type FocusState } from "@/lib/focus";
import { dateInput } from "./shared";

const KEY = "nucleus-home-focus";

function chime() {
  try {
    const audio = new AudioContext();
    for (const [at, pitch] of [[0, 660], [0.25, 880]] as const) {
      const tone = audio.createOscillator();
      const gain = audio.createGain();
      tone.frequency.value = pitch;
      gain.gain.setValueAtTime(0.15, audio.currentTime + at);
      gain.gain.exponentialRampToValueAtTime(0.001, audio.currentTime + at + 0.4);
      tone.connect(gain).connect(audio.destination);
      tone.start(audio.currentTime + at);
      tone.stop(audio.currentTime + at + 0.4);
    }
  } catch { /* no audio device */ }
}

export default function FocusTimer({ timezone }: { timezone: string }) {
  const day = () => dateInput(new Date().toISOString(), timezone);
  const [state, setState] = useState<FocusState>(() => restore(localStorage.getItem(KEY), day()));
  const [now, setNow] = useState(Date.now);
  const save = (next: FocusState) => {
    localStorage.setItem(KEY, JSON.stringify(next));
    setState(next);
  };
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    // Another tab of the dashboard changed the timer.
    const sync = (event: StorageEvent) => { if (event.key === KEY) setState(restore(event.newValue, day())); };
    window.addEventListener("storage", sync);
    return () => { window.clearInterval(timer); window.removeEventListener("storage", sync); };
  }, []); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => {
    const { state: next, ended } = tick(state, now, day());
    if (next === state) return;
    save(next);
    if (ended) {
      chime();
      const body = ended === "focus" ? `${PHASE_NAME[next.phase]} of ${clock(next.left)} next.` : "Time to focus again.";
      if ("Notification" in window && Notification.permission === "granted") {
        new Notification(ended === "focus" ? "Focus session finished" : "Break finished", { body, tag: KEY });
      }
    }
  }, [now, state]); // eslint-disable-line react-hooks/exhaustive-deps
  const running = state.endsAt !== null;
  function toggle() {
    if (!running && "Notification" in window && Notification.permission === "default") void Notification.requestPermission();
    save(running ? pause(state, Date.now()) : start(state, Date.now()));
  }
  return <span className={`home-focus home-focus-${state.phase}`} role="group" aria-label="Focus timer">
    <span className="home-focus-phase">{PHASE_NAME[state.phase]}</span>
    <time className="home-focus-clock" aria-live="off">{clock(remaining(state, now))}</time>
    <button onClick={toggle} aria-label={running ? "Pause" : "Start"}>{running ? "Pause" : "Start"}</button>
    <button onClick={() => save(reset(state))} aria-label="Reset the timer">Reset</button>
    {state.phase !== "focus" && <button onClick={() => save(skip(state))}>Skip break</button>}
    <span className="home-muted">{state.done} today</span>
  </span>;
}
