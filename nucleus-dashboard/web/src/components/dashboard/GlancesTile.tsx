import Tile from "@/components/Tile";
import { type Glances } from "@/lib/api";

// The "recent" tile of the status page. Its one glance, the latest diary
// entry, was removed with the diary page (ADR-052, ninth round); the route
// still answers, with no glance in it.
export default function GlancesTile({ data }: { data: Glances | null }) {
  if (!data) {
    return <Tile label="recent" status="…" statusKind="idle" />;
  }
  return (
    <Tile label="recent" status="OK" statusKind="ok">
      <div className="text-[12px] text-[var(--color-nucleus-faint)]">no recent activity to show</div>
    </Tile>
  );
}
