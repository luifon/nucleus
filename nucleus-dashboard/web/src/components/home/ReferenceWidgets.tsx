import { useState } from "react";
import { getHomeStudy } from "@/lib/api/home";
import type { VaultHome } from "@/lib/api/generated/VaultHome";
import type { WellbeingPoint } from "@/lib/api/generated/WellbeingPoint";
import { useFetch, usePollWhile, type FetchState } from "@/lib/hooks";
import { displayDate, FolderLink, NoteLink, palette, SettingWarning, SourceError, Tile } from "./shared";

type VaultWidgetProps = { vault: FetchState<VaultHome>; filters: string[]; timezone: string };
const matches = (filters: string[], name: string) => !filters.length || filters.includes(name);

export function StudyWidget({ vault, filters, timezone, refresh, studyTitle, studyLinkLabel }: VaultWidgetProps & {
  refresh: number; studyTitle: string; studyLinkLabel: string;
}) {
  const state = useFetch(getHomeStudy, [refresh]);
  usePollWhile(state.refetch, true, 60_000);
  const data = state.data;
  const hours = (seconds: number) => `${(seconds / 3600).toFixed(1)} h`;
  return <Tile title={studyTitle} accent={palette[3]} kind="home-study" scrollBody bodyProps={{ tabIndex: 0, "aria-label": "Study progress details" }}>
    <SourceError error={state.error} retained={!!data} />
    {state.loading && <p className="home-muted">Loading study progress…</p>}
    {data && <>
      {Date.now() - Date.parse(data.refreshed_at) > 86_400_000 &&
        <p className="home-warning">Last study snapshot · {displayDate(data.refreshed_at, timezone)}</p>}
      {[data.total, ...data.classes.filter((item) => matches(filters, item.name))].map((item, index) => {
        const percentage = item.total_seconds > 0 ? Math.round(item.completed_seconds / item.total_seconds * 100) : 0;
        return <div className="home-progress" key={`${index}:${item.name}`} style={{ color: index ? palette[2] : palette[3] }}>
          <h3>{index ? `Current class · ${item.name}` : item.name}</h3>
          <div className="home-controls home-hours"><strong>{percentage}%</strong>
            <span className="home-muted home-push">{hours(item.completed_seconds)} / {hours(item.total_seconds)}</span></div>
          <progress aria-label={`${item.name} progress`} max={100} value={percentage} />
          <small>{hours(item.total_seconds - item.completed_seconds)} remaining{!item.exact && " · estimated"}</small>
        </div>;
      })}
    </>}
    {vault.data?.study_note && <NoteLink note={vault.data.study_note} vault={vault.data.vault_name} label={studyLinkLabel} />}
  </Tile>;
}

function VaultState({ vault }: { vault: FetchState<VaultHome> }) {
  return <>
    <SourceError error={vault.error} retained={!!vault.data} />
    {vault.loading && <p className="home-muted">Reading the vault…</p>}
  </>;
}

export function ProjectsWidget({ vault, timezone, settingsWarning }: VaultWidgetProps & { settingsWarning?: boolean }) {
  return <Tile title="Active projects" accent={palette[3]} kind="home-projects" scrollBody bodyProps={{ tabIndex: 0, "aria-label": "Active project list" }}>
    <SettingWarning active={settingsWarning} />
    <VaultState vault={vault} />
    {vault.data && (vault.data.projects.length ? <>
      {vault.data.projects.map((project) => <div className="home-note-row" key={project.note.path}>
        <NoteLink note={project.note} vault={vault.data!.vault_name} />
        <small>{displayDate(project.activity, timezone)} · {project.evidence}</small>
      </div>)}
    </> : <p className="home-muted">No activity in the last 14 days.</p>)}
  </Tile>;
}

export function AreasWidget({ vault }: VaultWidgetProps) {
  return <Tile title="Areas" accent={palette[2]} kind="home-areas">
    <VaultState vault={vault} />
    <div className="home-controls">
      {vault.data?.areas.map((area) => {
        const vaultName = vault.data!.vault_name;
        if (area.folder) return <FolderLink key={area.folder} folder={area.folder} vault={vaultName} label={area.title} />;
        if (area.note) return <NoteLink key={area.note.path} note={area.note} vault={vaultName} />;
        return <span key={area.title}>{area.title}</span>;
      })}
      {vault.data && !vault.data.areas.length && <p className="home-muted">No areas in this view.</p>}
    </div>
  </Tile>;
}

export function RecentWidget({ vault }: VaultWidgetProps) {
  return <Tile title="Recently touched" accent={palette[5]} kind="home-recent">
    <VaultState vault={vault} />
    {vault.data && (vault.data.recent.length ? <div className="home-scroll home-notes" tabIndex={0} aria-label="Recently touched notes">
      {vault.data.recent.map((note) => <div className="home-note-row" key={note.path}>
        <NoteLink note={note} vault={vault.data!.vault_name} />
        <small>{note.path.slice(0, note.path.lastIndexOf("/"))}</small>
      </div>)}
    </div> : <p className="home-muted">No recent notes in this view.</p>)}
  </Tile>;
}

const dimensions = [
  { id: "mental", label: "Mental", tint: palette[0], index: 0 },
  { id: "physical", label: "Physical", tint: palette[3], index: 1 },
  { id: "spiritual", label: "Spiritual", tint: palette[2], index: 2 },
];
const dayMs = 86_400_000;

export function WellbeingWidget({ vault, filters, timezone }: VaultWidgetProps) {
  const [selected, setSelected] = useState<string | null>(null);
  const series = dimensions.filter((dimension) => matches(filters, dimension.id));
  const points = vault.data?.wellbeing.filter((point) => series.some(({ index }) => point.ratings[index] != null)) ?? [];
  const latest = points.at(-1);
  const point = points.find(({ date }) => date === selected) ?? latest;
  const start = Date.parse(vault.data?.wellbeing_start ?? "");
  const x = (date: string) => 24 + (Date.parse(date) - start) / dayMs * 272 / 29;
  const y = (rating: number) => 116 - (rating - 1) * 25;
  const display = (date: string) => displayDate(date, timezone);
  function plot(index: number, tint: string) {
    let previous: WellbeingPoint | null = null;
    return points.map((sample) => {
      const rating = sample.ratings[index];
      const lastRating = previous?.ratings[index];
      const segment = previous && lastRating != null && rating != null ?
        <line x1={x(previous.date)} y1={y(lastRating)} x2={x(sample.date)} y2={y(rating)} stroke={tint} strokeWidth={2} /> : null;
      previous = rating == null ? null : sample;
      return rating == null ? null : <g key={sample.date}>{segment}<circle cx={x(sample.date)} cy={y(rating)} r={3} fill={tint} /></g>;
    });
  }
  return <Tile title="Wellbeing · 30 days" accent={palette[4]} kind="home-wellbeing">
    <VaultState vault={vault} />
    {point ? <>
      <div className="home-chart-selection" aria-live="polite">
        <p className="home-muted">{point === latest ? "Latest check-in" : "Check-in"} · {display(point.date)}</p>
        <div className="home-scores">{series.map(({ label, tint, index }) => <div key={label} style={{ color: tint }}>
          <span>{label}</span><strong>{point.ratings[index] == null ? "—" : `${point.ratings[index]} / 5`}</strong>
        </div>)}</div>
      </div>
      <svg className="home-chart" viewBox="0 0 320 144" role="group" aria-label="Wellbeing ratings by date, scale 1 to 5">
        {[1, 2, 3, 4, 5].map((rating) => <g key={rating}>
          <line x1={24} x2={296} y1={y(rating)} y2={y(rating)} className="home-gridline" />
          <text x={13} y={y(rating) + 4} textAnchor="end">{rating}</text>
        </g>)}
        {[0, 10, 20, 29].map((offset) => {
          const date = new Date(start + offset * dayMs).toISOString().slice(0, 10);
          return <text key={offset} x={x(date)} y={137} textAnchor="middle">{display(date)}</text>;
        })}
        <line x1={x(point.date)} x2={x(point.date)} y1={13} y2={116} className="home-chart-cursor" />
        {series.map(({ id, index, tint }) => <g key={id}>{plot(index, tint)}</g>)}
        {points.map((sample, i) => {
          const center = x(sample.date);
          const left = i === 0 ? Math.max(16, center - 14) : (center + x(points[i - 1].date)) / 2;
          const right = i === points.length - 1 ? Math.min(304, center + 14) : (center + x(points[i + 1].date)) / 2;
          return <rect key={sample.date} className="home-chart-hit" x={left} y={10} width={right - left} height={111}
            tabIndex={0} role="button" aria-label={`Check-in for ${display(sample.date)}`}
            aria-pressed={point.date === sample.date} onClick={() => setSelected(sample.date)} onKeyDown={(event) => {
              if (event.key === "Enter" || event.key === " ") {
                event.preventDefault();
                setSelected(sample.date);
              }
            }} />;
        })}
      </svg>
    </> : vault.data && <p className="home-muted">No check-ins in the last 30 days.</p>}
    {vault.data?.wellbeing_note && <NoteLink note={vault.data.wellbeing_note} vault={vault.data.vault_name} label="Open check-ins" />}
  </Tile>;
}
