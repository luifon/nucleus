import { Fragment, useState, type FormEvent } from "react";
import { ApiError } from "@/lib/api/client";
import { editAttention, fileAttention, getAttention, getAttentionHistory, isOfflineNote } from "@/lib/api/home";
import type { OfflineNoteReply } from "@/lib/api/generated/OfflineNoteReply";
import type { AttentionEdit } from "@/lib/api/generated/AttentionEdit";
import type { AttentionHistory } from "@/lib/api/generated/AttentionHistory";
import type { AttentionRow } from "@/lib/api/generated/AttentionRow";
import type { AttentionItem } from "@/lib/api/generated/AttentionItem";
import type { LedgerOrigin } from "@/lib/api/generated/LedgerOrigin";
import type { NotesBlock } from "@/lib/api/generated/NotesBlock";
import type { AttentionHome } from "@/lib/api/generated/AttentionHome";
import { useFetch, usePollWhile } from "@/lib/hooks";
import { color, dateInput, displayDate, palette, SettingWarning, SourceError, Tile } from "./shared";

type Mode = "Attention" | "By date" | "History";
type Patch = Omit<AttentionEdit, "expected_updated_at">;
const scheduleFields = [
  ["planned_at", "Do on"],
  ["deferred_until", "Snooze until"],
  ["due_at", "Deadline"],
] as const;

const historyLabels: Record<string, string> = {
  title: "Title", description: "Description", source_url: "Source URL",
  status: "Status", priority: "Priority", due_at: "Deadline",
  planned_at: "Do on", deferred_until: "Snooze until",
};

export function historyDetails(detail: unknown, fallback: string): string[] {
  const value = detail as { actor?: unknown; changes?: Record<string, { old: unknown; new: unknown }>; summary?: unknown; status?: unknown } | null;
  const display = (item: unknown) => item === null ? "unset" : String(item);
  const lines = Object.entries(value?.changes ?? {}).flatMap(([field, change]) =>
    change && typeof change === "object" && "old" in change && "new" in change
      ? [`${historyLabels[field] ?? field} changed from ${display(change.old)} to ${display(change.new)}`]
      : []);
  const summary = value?.summary ?? value?.status;
  if (!lines.length) lines.push(typeof summary === "string" ? summary : fallback);
  if (typeof value?.actor === "string") lines.unshift(value.actor);
  return lines;
}

export function keepEditedRow(rows: AttentionRow[], latest: AttentionRow[], draft: AttentionRow | null) {
  if (!draft || rows.some(({ item }) => item.id === draft.item.id)) return rows;
  return [...rows, latest.find(({ item }) => item.id === draft.item.id) ?? draft];
}

/// The list to show, or null. With no answer and no usable copy there is no
/// list: no counts, views or filing form (it needs the list's categories);
/// only the offline note and the offline notes are shown.
export function shownList(home: AttentionHome | null | undefined): AttentionHome | null {
  return !home || home.origin?.source === "unavailable" ? null : home;
}

/// Each category of the filter with its number of open tasks that the list can
/// show, 0 included. A selected category that the list no longer has stays, so
/// that it can be deselected.
export function categoryCounts({ categories, rows }: Pick<AttentionHome, "categories" | "rows">,
  selected: Iterable<string>): [category: string, count: number][] {
  const counts = new Map<string, number>([...categories, ...selected].map((category) => [category, 0]));
  for (const { item, visible } of rows) {
    const count = counts.get(item.category);
    if (visible && count !== undefined) counts.set(item.category, count + 1);
  }
  return [...counts];
}

export default function AttentionWidget({ filters, colors, timezone, refresh, settingsWarning }: {
  filters: string[]; colors: Record<string, string | undefined>; timezone: string; refresh: number; settingsWarning?: boolean;
}) {
  const queue = useFetch(getAttention, [refresh]);
  usePollWhile(queue.refetch, true, 60_000);
  const [mode, setMode] = useState<Mode>("Attention");
  const [categories, setCategories] = useState(new Set(filters));
  const [draft, setDraft] = useState<AttentionRow | null>(null);
  const [filing, setFiling] = useState(false);
  const data = shownList(queue.data);
  const shownRows = data ? (mode === "History" ? data.rows :
    (mode === "By date" ? data.by_date : data.attention).map((index) => data.rows[index]))
    .filter(({ item }) => !categories.size || categories.has(item.category)) : [];
  const rows = keepEditedRow(shownRows, data?.rows ?? [], draft);

  return <Tile title="What Needs Me" accent={palette[0]} kind="home-queue" actions={data &&
    <div className="home-controls home-counts">
      <span className="home-overdue">{data.overdue} overdue</span>
      <span className="home-urgent">{data.urgent} urgent</span>
    </div>}>
    <SettingWarning active={settingsWarning} />
    <SourceError error={queue.error} retained={!!queue.data} />
    {queue.loading && <p className="home-muted">Loading tasks…</p>}
    {queue.data?.origin && <OfflineNote origin={queue.data.origin} timezone={timezone} />}
    {queue.data?.notes && <OfflineNotes block={queue.data.notes} timezone={timezone} />}
    {data && <>
      <div className="home-controls">
        {(["Attention", "By date", "History"] as const).map((option) =>
          <button key={option} aria-pressed={mode === option} onClick={() => setMode(option)}>{option}</button>)}
        <button className="home-push" aria-expanded={filing} onClick={() => setFiling(!filing)}>+ File task</button>
      </div>
      {filing && <FileTask categories={data.categories} onClose={() => setFiling(false)} onSave={queue.refetch} />}
      <details className="home-filters">
        <summary>{categories.size ? `Categories (${categories.size})` : "All categories"}</summary>
        <div className="home-controls">
          {categoryCounts(data, categories).map(([category, count]) =>
            <label key={category} style={{ color: colors[category] ?? color(category) }}>
              <input type="checkbox" checked={categories.has(category)} onChange={(event) => {
                const next = new Set(categories);
                if (event.target.checked) next.add(category);
                else next.delete(category);
                setCategories(next);
              }} />{category} ({count})
            </label>)}
          {!!categories.size && <button onClick={() => setCategories(new Set())}>Clear</button>}
        </div>
      </details>
      <div className="home-scroll home-task-list" tabIndex={0} aria-label="Tasks">
        {rows.length === 0 ? <p className="home-muted">No items in this view.</p> :
          <table aria-label="What Needs Me">
            <thead><tr>{["Task", "Category", "Do on", "Deadline"].map((heading) => <th key={heading} scope="col">{heading}</th>)}</tr></thead>
            <tbody>{rows.map((row, index) => {
              const { item, level, date } = row;
              return (
                <Fragment key={item.id}>
                  {mode === "By date" && (index === 0 || date !== rows[index - 1].date) &&
                    <tr><td className="home-muted home-date-group" colSpan={4}>{date ? displayDate(date, timezone) : "Unscheduled"}</td></tr>}
                  <tr>
                    <td className="home-task-title">
                      <button className="home-text-button" aria-expanded={draft?.item.id === item.id} onClick={() => {
                        setDraft(draft?.item.id === item.id ? null : row);
                      }}>{item.title}</button>
                      {mode === "History" && <small>{item.status.replaceAll("_", " ")}</small>}
                    </td>
                    <td style={{ color: colors[item.category] ?? color(item.category) }}>{item.category}</td>
                    <td className="home-task-date"><TaskDate value={item.planned_at} label="Do on" timezone={timezone} /></td>
                    <td className="home-task-date"><TaskDate value={item.due_at} label="Deadline" timezone={timezone} />
                      {mode !== "History" && level !== "normal" && <small className={`home-${level}`}>{level === "overdue" ? "Overdue" : "Urgent"}</small>}
                      {item.holiday && <small className="home-holiday" title={item.holiday}>Holiday</small>}
                    </td>
                  </tr>
                  {draft?.item.id === item.id && <tr><td className="home-edit-cell" colSpan={4}>
                    <TaskEditor item={draft.item} timezone={timezone} changed={draft.item.updated_at !== item.updated_at}
                      onClose={() => setDraft(null)} onSave={queue.refetch} onConflict={queue.refetch} />
                  </td></tr>}
                </Fragment>);
            })}</tbody>
          </table>}
      </div>
    </>}
  </Tile>;
}

const copyTime: Intl.DateTimeFormatOptions = { year: "numeric", month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" };

/// Shown when the list was read from the homelab's copy.
export function OfflineNote({ origin, timezone }: { origin: LedgerOrigin; timezone: string }) {
  if (origin.source === "unavailable") {
    return <p className="home-offline home-overdue" role="status" title={origin.note}>
      Homelab offline and its copy cannot be read: the list cannot be shown.
      {" "}A new task can be written as a note in the vault's Needs-me folder.
    </p>;
  }
  if (origin.source !== "snapshot") return null;
  return <p className="home-offline" role="status" title={origin.note}>
    Homelab offline, copy of {origin.taken_at ? displayDate(origin.taken_at, timezone, copyTime) : "unknown time"}.
    {" "}New tasks are written as notes; edits wait until it is back.
  </p>;
}

/// Offline notes in the vault's notes folder that are not on the list yet.
/// Shown apart from the list.
export function OfflineNotes({ block, timezone }: { block: NotesBlock; timezone: string }) {
  return <section className="home-pending" aria-label={block.label}>
    <h4>{block.label}</h4>
    {block.error && <p className="home-overdue">{block.error}</p>}
    <ul>
      {block.notes.map((entry) => <li key={entry.file} className={entry.note ? "home-overdue" : undefined}>
        {entry.title}<small> {entry.file}, changed {displayDate(entry.modified, timezone, copyTime)}</small>
        {entry.note && <small> {entry.note}</small>}
      </li>)}
    </ul>
  </section>;
}

function TaskDate({ value, label, timezone }: { value: string | null; label: string; timezone: string }) {
  return value ? <time dateTime={value}><span className="home-date-label">{label} </span>{displayDate(value, timezone)}</time> : <span className="home-task-no-date" aria-label={`No ${label.toLowerCase()}`}>—</span>;
}

/// What the form shows after the dashboard answered 202: the task was
/// written as an offline note. The form stays open with the note's path and
/// state until the operator closes it, also when the list's refresh fails.
export function OfflineNoteWritten({ reply, onClose }: { reply: OfflineNoteReply; onClose: () => void }) {
  return <section className="home-form" aria-label="Written as an offline note" role="status">
    <p>{reply.note}</p>
    <p className="home-muted">Note: <code>{reply.offline_note.path}</code></p>
    <p className="home-muted">State: {reply.offline_note.state === "waiting"
      ? "waiting in the notes folder; the homelab adds the task when the note reaches it"
      : reply.offline_note.state}</p>
    <div className="home-controls"><button type="button" autoFocus onClick={onClose}>Close</button></div>
  </section>;
}

function FileTask({ categories, onClose, onSave }: { categories: string[]; onClose: () => void; onSave: () => void }) {
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [noted, setNoted] = useState<OfflineNoteReply | null>(null);
  const [requestId] = useState(() => crypto.randomUUID());
  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const fields = new FormData(event.currentTarget);
    setBusy(true);
    setError(null);
    try {
      const reply = await fileAttention({
        request_id: requestId, title: String(fields.get("title")), category: String(fields.get("category")),
        description: String(fields.get("description") ?? "").trim() || null,
        planned_at: String(fields.get("planned_at") ?? "") || null,
        due_at: String(fields.get("due_at") ?? "") || null, urgent: fields.has("urgent"),
      });
      onSave();
      if (isOfflineNote(reply)) setNoted(reply);
      else onClose();
    } catch (error) {
      setError(error instanceof Error ? error.message : String(error));
      setBusy(false);
    }
  }
  if (noted) return <OfflineNoteWritten reply={noted} onClose={onClose} />;
  return <form className="home-form" aria-label="File task" onSubmit={submit}>
    <fieldset disabled={busy}>
      <div className="home-form-fields">
        <label>Task title<input autoFocus name="title" required maxLength={300} /></label>
        <label>Category<select name="category" required defaultValue={categories.length === 1 ? categories[0] : ""}>
          <option value="" disabled>Choose category</option>
          {categories.map((category) => <option key={category}>{category}</option>)}
        </select></label>
        <label className="home-wide">Description<textarea name="description" rows={2} /></label>
        <label>Do on<input name="planned_at" type="date" /></label>
        <label>Deadline<input name="due_at" type="date" /></label>
        <label className="home-check"><input name="urgent" type="checkbox" /> Explicitly urgent</label>
      </div>
      {!categories.length && <p className="home-muted">Add an approved category with <code>nucleus needs-me category-add</code> before filing a task.</p>}
      <SourceError error={error} />
      <div className="home-controls"><button type="submit" disabled={!categories.length}>File task</button><button type="button" onClick={onClose}>Close</button></div>
    </fieldset>
  </form>;
}

function TaskEditor({ item, timezone, changed, onClose, onSave, onConflict }: {
  item: AttentionItem; timezone: string; changed: boolean; onClose: () => void; onSave: () => void; onConflict: () => void;
}) {
  const [error, setError] = useState<string | null>(null);
  const [saveConflict, setSaveConflict] = useState(false);
  const [historyError, setHistoryError] = useState<string | null>(null);
  const [history, setHistory] = useState<AttentionHistory | null>(null);
  const [loadingHistory, setLoadingHistory] = useState(false);
  const [busy, setBusy] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const done = ["completed", "cancelled"].includes(item.status);
  const originalDate = (key: typeof scheduleFields[number][0]) => {
    const value = item[key];
    return value ? dateInput(value, timezone) : "";
  };
  async function save(patch: Patch) {
    setBusy(true);
    setError(null);
    try {
      await editAttention(item.id, { expected_updated_at: item.updated_at, ...patch });
      onSave();
      onClose();
    } catch (error) {
      if (error instanceof ApiError && error.status === 409) {
        onConflict();
        setSaveConflict(true);
      } else setError(error instanceof Error ? error.message : String(error));
      setBusy(false);
    }
  }
  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const fields = new FormData(event.currentTarget);
    const patch: Patch = {};
    for (const [key] of scheduleFields) {
      const value = String(fields.get(key) ?? "");
      if (value !== originalDate(key)) patch[key] = value || null;
    }
    const urgent = fields.has("urgent");
    if (urgent !== (item.priority === "urgent")) patch.urgent = urgent;
    if (Object.keys(patch).length) void save(patch);
    else onClose();
  }
  async function showHistory() {
    setLoadingHistory(true);
    setHistoryError(null);
    try { setHistory(await getAttentionHistory(item.id)); }
    catch (error) { setHistoryError(error instanceof Error ? error.message : String(error)); }
    finally { setLoadingHistory(false); }
  }
  return <form className="home-form" onSubmit={submit} aria-label={`Edit ${item.title}`}>
    <fieldset disabled={busy}>
      {item.holiday && <p className="home-holiday-note">{item.holiday}</p>}
      {item.description && <p className="home-description">{item.description}</p>}
      {item.source_url && /^https?:\/\//i.test(item.source_url) &&
        <a className="home-link" href={item.source_url} target="_blank" rel="noopener noreferrer">Open source</a>}
      <div className="home-form-fields">
        {scheduleFields.map(([key, label]) => <label key={key}>{label}<input type="date" name={key} defaultValue={originalDate(key)} /></label>)}
        <label className="home-check"><input type="checkbox" name="urgent" defaultChecked={item.priority === "urgent"} /> Explicitly urgent</label>
      </div>
      {(changed || saveConflict) && <p className="home-warning" role="alert">This task changed while you were editing. Your draft is still here.</p>}
      <SourceError error={error || historyError} />
      <div className="home-controls">
        <button type="submit">Save schedule</button>
        {!done && <button type="button" onClick={() => void save({ status: "completed" })}>Mark done</button>}
        {!done && <button type="button" onClick={() => setCancelling(true)}>Cancel task</button>}
        {done && item.owner === "operator" && <button type="button" onClick={() => void save({ status: "open" })}>Reopen</button>}
        {!history && <button type="button" disabled={loadingHistory} onClick={() => void showHistory()}>Show history</button>}
        <button type="button" onClick={onClose}>Close</button>
      </div>
      {cancelling && <div className="home-controls">
        <span>Cancel this task?</span>
        <button type="button" onClick={() => void save({ status: "cancelled" })}>Confirm cancellation</button>
        <button type="button" onClick={() => setCancelling(false)}>Keep task</button>
      </div>}
      {history && <ol className="home-history">{history.events.map((entry) => {
        return <li key={entry.id}>{displayDate(entry.occurred_at, timezone)} · {historyDetails(entry.detail, entry.event_type).join(" · ")}</li>;
      })}</ol>}
    </fieldset>
  </form>;
}
