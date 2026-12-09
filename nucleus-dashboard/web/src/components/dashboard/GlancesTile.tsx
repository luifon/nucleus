import { Link } from "react-router-dom";
import { BookOpen } from "lucide-react";
import Tile from "@/components/Tile";
import { type Glances } from "@/lib/api";

export default function GlancesTile({ data }: { data: Glances | null }) {
  if (!data) {
    return <Tile label="recent" status="…" statusKind="idle" />;
  }
  return (
    <Tile label="recent" status="OK" statusKind="ok">
      <ul className="space-y-2 text-[12px]">
        {data.latest_diary && (
          <Glance
            to={`/diary?agent=${encodeURIComponent(data.latest_diary.agent)}`}
            Icon={BookOpen}
            label="diary"
            primary={data.latest_diary.first_section ?? `${data.latest_diary.agent} · ${data.latest_diary.date}`}
            secondary={`${data.latest_diary.agent} · ${data.latest_diary.date}`}
          />
        )}
      </ul>
    </Tile>
  );
}

function Glance({
  to,
  Icon,
  label,
  primary,
  secondary,
  leading,
}: {
  to: string;
  Icon: React.ComponentType<{ size?: number; strokeWidth?: number; className?: string }>;
  label: string;
  primary: string;
  secondary: string;
  leading?: React.ReactNode;
}) {
  return (
    <li>
      <Link
        to={to}
        className="block rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-bg)] px-2 py-1.5 text-[var(--color-nucleus-text)] transition-colors hover:border-[var(--color-nucleus-accent)]"
      >
        <div className="flex items-center gap-1.5 text-[10px] uppercase tracking-widest text-[var(--color-nucleus-faint)] opacity-70">
          <Icon size={10} strokeWidth={1.75} />
          {label}
          {leading && <span className="ml-auto">{leading}</span>}
        </div>
        <div className="mt-0.5 truncate text-[12px]" title={primary}>{primary}</div>
        <div className="text-[10px] text-[var(--color-nucleus-faint)]">{secondary}</div>
      </Link>
    </li>
  );
}
