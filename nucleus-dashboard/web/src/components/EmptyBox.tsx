import type { ComponentType, ReactNode } from "react";

/** The dashboard's empty state: a bordered box with an icon and a line of
 *  faint text. */
export default function EmptyBox({
  Icon,
  children,
}: {
  Icon: ComponentType<{ size?: number; strokeWidth?: number }>;
  children: ReactNode;
}) {
  return (
    <div className="flex items-center gap-2 rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-surface)] px-3 py-6 text-sm text-[var(--color-nucleus-faint)]">
      <Icon size={14} strokeWidth={1.75} />
      {children}
    </div>
  );
}
