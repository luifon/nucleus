import { useRef, useState } from "react";
import { getHomeCalendar } from "@/lib/api/home";
import type { Calendar } from "@/lib/api/generated/Calendar";
import type { CalendarEvent } from "@/lib/api/generated/CalendarEvent";
import type { CalendarReply } from "@/lib/api/generated/CalendarReply";
import { useFetch, usePollWhile } from "@/lib/hooks";
import { color, dateInput, displayDate, palette, SettingWarning, SourceError, Tile } from "./shared";

const replies: Record<CalendarReply, string> = { pending: "not answered", accepted: "accepted", declined: "declined", tentative: "maybe" };

const instant = { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hourCycle: "h23" } as const;

/// The "as of" line of a delivered calendar file (ADR-054), and the Mac's
/// failed read when there is one. Nothing for the live source.
export function DeliveryNote({ feed, timezone }: { feed: Calendar; timezone: string }) {
  if (feed.source !== "file") return null;
  const when = feed.asOf ? displayDate(feed.asOf, timezone, instant) : null;
  let line = null;
  if (when && feed.writtenInFuture) {
    line = <p className="home-warning home-calendar-asof" role="status">Calendar as of {when}: that time is in the future</p>;
  } else if (when && feed.state === "fresh") {
    line = <p className="home-muted home-calendar-asof">Calendar as of {when} (fresh)</p>;
  } else if (when && (feed.state === "late" || feed.state === "old")) {
    line = <p className="home-warning home-calendar-asof" role="status">Calendar from {when} ({feed.state})</p>;
  }
  return <>
    {line}
    {feed.problem && <Problem text={`The Mac could not read the calendar at ${displayDate(feed.problem.triedAt, timezone, instant)}: ${feed.problem.reason}`} />}
  </>;
}

/// The failed read, at most three lines high: a longer reason scrolls in
/// its box (focusable, for the keyboard) and is whole in the title.
function Problem({ text }: { text: string }) {
  return <p className="home-warning home-calendar-problem" role="status" title={text} tabIndex={0}>{text}</p>;
}

/// The week or month grid. A day the file does not cover is drawn as not
/// delivered, never as an empty day.
export function CalendarGrid({ feed, day, monthly, timezone, visible, tintFor, onSelect }: {
  feed: Calendar; day: string; monthly: boolean; timezone: string;
  visible: (event: CalendarEvent) => boolean; tintFor: (name: string) => string; onSelect: (date: string) => void;
}) {
  return <div className="home-calendar-grid">
    {["M", "T", "W", "T", "F", "S", "S"].map((name, index) => <span key={index} className="home-muted">{name}</span>)}
    {feed.days.map((entry) => {
      const calendars = new Set(entry.events.map((index) => feed.events[index]).filter(visible).map(({ calendar }) => calendar));
      const label = displayDate(entry.date, timezone, { weekday: "long", month: "long", day: "numeric" });
      const classes = [
        monthly && entry.date.slice(0, 7) !== day.slice(0, 7) ? "home-outside-month" : "",
        entry.delivered ? "" : "home-not-delivered",
      ].filter(Boolean).join(" ");
      return <button className={classes}
        key={entry.date} aria-pressed={day === entry.date}
        aria-label={!entry.delivered ? `${label}, not delivered` : calendars.size ? `${label}, has events` : label}
        onClick={() => onSelect(entry.date)}>
        {Number(entry.date.slice(-2))}
        {!entry.delivered && <small className="home-not-delivered-label">not delivered</small>}
        <span className="home-markers" aria-hidden="true">
          {[...calendars].map((name) => <span key={name} style={{ background: tintFor(name) }} />)}
        </span>
      </button>;
    })}
  </div>;
}

/// The text shown when the selected day lists no events.
export function emptyDayText(feed: Calendar | undefined, day: string, failed: boolean) {
  if (!feed) return failed ? "Calendar data unavailable." : "Loading calendar…";
  if (feed.source === "file" && feed.state === "none") return "No calendar delivered";
  if (feed.days.find((entry) => entry.date === day)?.delivered === false) return "Not delivered: this day is outside the delivered calendar.";
  return "No meetings for this day.";
}

function periodKey(day: string, monthly: boolean) {
  const date = new Date(`${day}T00:00:00Z`);
  if (monthly) date.setUTCDate(1);
  else date.setUTCDate(date.getUTCDate() - ((date.getUTCDay() + 6) % 7));
  return date.toISOString().slice(0, 10);
}

export default function CalendarWidget({ filters, colors, timezone, refresh, settingsWarning, settingNotes }: {
  filters: string[]; colors: Record<string, string | undefined>; timezone: string; refresh: number; settingsWarning?: boolean;
  settingNotes?: string[];
}) {
  const today = () => dateInput(new Date().toISOString(), timezone);
  const [day, setDay] = useState(today);
  const [monthly, setMonthly] = useState(false);
  const [selected, setSelected] = useState("");
  const [eventIndex, setEventIndex] = useState<number | null>(null);
  const key = periodKey(day, monthly);
  const cache = useRef(new Map<string, Awaited<ReturnType<typeof getHomeCalendar>>>());
  const period = monthly ? "month" : "week";
  const cacheKey = `${period}:${key}`;
  const state = useFetch(async (signal) => {
    const feed = await getHomeCalendar(key, period, signal);
    if (!signal?.aborted) {
      cache.current.delete(cacheKey);
      cache.current.set(cacheKey, feed);
      if (cache.current.size > 8) cache.current.delete(cache.current.keys().next().value!);
    }
    return feed;
  }, [cacheKey, refresh]);
  usePollWhile(state.refetch, true, 60_000);
  const feed = cache.current.get(cacheKey);
  const tintFor = (name: string) => colors[name] ?? color(name);
  const choices = (feed?.calendars ?? []).filter((name) => !filters.length || filters.includes(name));
  const visible = (event: CalendarEvent) => choices.includes(event.calendar) && (!selected || selected === event.calendar);
  const events = feed?.days.find((entry) => entry.date === day)?.events.filter((index) => visible(feed.events[index])) ?? [];
  const time = (date: string) => displayDate(date, timezone, { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
  function goTo(value: string) { setDay(value); setEventIndex(null); }
  function move(direction: number) {
    const date = new Date(`${day}T00:00:00Z`);
    if (monthly) {
      date.setUTCDate(1);
      date.setUTCMonth(date.getUTCMonth() + direction);
    } else date.setUTCDate(date.getUTCDate() + 7 * direction);
    goTo(date.toISOString().slice(0, 10));
  }
  return <Tile title="Calendars" accent={palette[1]} kind="home-calendar" actions={
    <div className="home-controls home-calendar-actions">
      <select aria-label="Filter calendars" value={selected} style={selected ? { color: tintFor(selected) } : undefined} onChange={(event) => {
        setSelected(event.target.value);
        setEventIndex(null);
      }}>
        <option value="">All calendars</option>
        {choices.map((name) => <option key={name} value={name}>{name}</option>)}
      </select>
      <button onClick={() => { setMonthly(!monthly); setEventIndex(null); }}>{monthly ? "Week" : "Month"}</button>
    </div>
  }>
    <SettingWarning active={settingsWarning} />
    {settingNotes?.map((text) => <p key={text} className="home-warning" role="status">{text}</p>)}
    <SourceError error={state.error} retained={!!feed} />
    {feed && <DeliveryNote feed={feed} timezone={timezone} />}
    <div className="home-controls">
      <button aria-label="Previous period" onClick={() => move(-1)}>‹</button>
      <span>{displayDate(day, timezone, { month: "short", year: "numeric" })}</span>
      <button aria-label="Next period" onClick={() => move(1)}>›</button>
      <button onClick={() => goTo(today())}>Today</button>
    </div>
    {feed ? <CalendarGrid feed={feed} day={day} monthly={monthly} timezone={timezone} visible={visible} tintFor={tintFor} onSelect={goTo} />
      : <div className="home-calendar-grid">
        {["M", "T", "W", "T", "F", "S", "S"].map((name, index) => <span key={index} className="home-muted">{name}</span>)}
      </div>}
    <h3>{displayDate(day, timezone, { weekday: "long", day: "numeric", month: "short" })}</h3>
    <div className="home-scroll home-agenda" tabIndex={0} aria-label="Meetings">
      {!events.length && <p className={feed?.state === "none" ? "home-warning" : "home-muted"}>{emptyDayText(feed, day, !!state.error)}</p>}
      {feed && events.map((index) => {
        const event = feed.events[index];
        const tint = tintFor(event.calendar);
        return <div key={index} className="home-event">
          <button className="home-text-button" aria-expanded={eventIndex === index}
            onClick={() => setEventIndex(eventIndex === index ? null : index)}>
            <span className="home-event-time" style={{ color: tint }}>{event.allDay ? "All day" : `${time(event.start)} - ${time(event.end)}`}</span>
            <span className="home-event-name">{event.title}{event.reply === "pending" && <small className="home-urgent home-unanswered">Not answered</small>}</span>
            <small className="home-event-source" style={{ color: tint }} title={event.calendar}>{event.calendar}</small>
          </button>
          {eventIndex === index && <div className="home-event-detail">
            <span>{event.allDay ? "All day" : `${displayDate(event.start, timezone)} ${time(event.start)} – ${displayDate(event.end, timezone)} ${time(event.end)}`}</span>
            {event.link && /^https?:\/\//i.test(event.link) &&
              <a className="home-link" href={event.link} target="_blank" rel="noopener noreferrer">Join call</a>}
            {event.location && event.location !== event.link && <span>{event.location}</span>}
            {event.attendees.length > 0 && <>
              <span>Invited</span>
              <ul className="home-event-people">
                {event.attendees.map((person, at) => <li key={person.email ?? at}>
                  {person.name ?? person.email}
                  {person.name && person.email && <small>{person.email}</small>}
                  {person.reply && <small>{replies[person.reply]}</small>}
                </li>)}
              </ul>
            </>}
          </div>}
        </div>;
      })}
    </div>
  </Tile>;
}
