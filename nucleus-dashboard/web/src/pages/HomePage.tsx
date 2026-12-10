import { useState, type ComponentType } from "react";
import AttentionWidget from "@/components/home/AttentionWidget";
import CalendarWidget from "@/components/home/CalendarWidget";
import FocusTimer from "@/components/home/FocusTimer";
import { AreasWidget, ProjectsWidget, RecentWidget, StudyWidget, WellbeingWidget } from "@/components/home/ReferenceWidgets";
import { displayDate, NoteLink, SourceError } from "@/components/home/shared";
import { getHomeLayout, getHomeVault } from "@/lib/api/home";
import { useFetch, type FetchState } from "@/lib/hooks";
import type { HomeLayout } from "@/lib/api/generated/HomeLayout";
import type { VaultHome } from "@/lib/api/generated/VaultHome";
import type { WidgetId } from "@/lib/api/generated/WidgetId";
import "./home.css";

type WidgetProps = {
  filters: string[];
  colors: Record<string, string | undefined>;
  timezone: string;
  refresh: number;
  settingsWarning: boolean;
  settingNotes: string[];
  studyTitle: string;
  studyLinkLabel: string;
  vault: FetchState<VaultHome>;
};

const widgets = {
  attention: AttentionWidget,
  calendars: CalendarWidget,
  "study-progress": StudyWidget,
  projects: ProjectsWidget,
  areas: AreasWidget,
  "recent-notes": RecentWidget,
  wellbeing: WellbeingWidget,
} satisfies Record<WidgetId, ComponentType<WidgetProps>>;

// The default arrangement shares the study column and aligns both rows at wide widths.
const referenceOrder: WidgetId[] = ["attention", "calendars", "study-progress", "areas", "projects", "recent-notes", "wellbeing"];

export default function HomePage() {
  const layout = useFetch(getHomeLayout);
  if (layout.data) return <Home layout={layout.data} />;
  return <div className="home-page">
    <SourceError error={layout.error} />
    {layout.loading ? <p className="home-muted">Loading home…</p> : <button onClick={layout.refetch}>Retry</button>}
  </div>;
}

function Home({ layout }: { layout: HomeLayout }) {
  const [refresh, setRefresh] = useState(0);
  const vault = useFetch(getHomeVault, [refresh]);
  const now = new Date().toISOString();
  const referenceLayout = layout.widgets.length === referenceOrder.length
    && layout.widgets.every(({ id }, index) => id === referenceOrder[index]);
  const tiles = layout.widgets.map(({ id, filters }) => {
    const Widget = widgets[id];
    const colors = id === "calendars" ? layout.calendar_colors : layout.attention_colors;
    return <Widget key={id} filters={filters} colors={colors} timezone={layout.timezone} vault={vault}
      refresh={refresh} settingsWarning={layout.warnings.includes(id)}
      settingNotes={layout.notes.filter((note) => note.widget === id).map((note) => note.text)} studyTitle={layout.study_title} studyLinkLabel={layout.study_link_label} />;
  });
  return <div className="home-page">
    <div className="home-toolbar home-controls">
      {vault.data?.home_note && <NoteLink note={vault.data.home_note} vault={vault.data.vault_name} label="Home note" />}
      <button onClick={() => setRefresh((count) => count + 1)}>Refresh</button>
      <FocusTimer timezone={layout.timezone} />
      <time className="home-push" dateTime={now}>
        {displayDate(now, layout.timezone, { weekday: "long", month: "long", day: "numeric" })}
      </time>
    </div>
    {layout.widgets.length === 0 && <p className="home-muted">No Home widgets configured.</p>}
    <div className={referenceLayout ? "home-grid home-reference-layout" : "home-grid"}>
      {referenceLayout ? <>
        {tiles[0]}{tiles[1]}
        <div className="home-study-column home-scroll">{tiles[2]}{tiles[3]}</div>
        {tiles.slice(4)}
      </> : tiles}
    </div>
  </div>;
}
