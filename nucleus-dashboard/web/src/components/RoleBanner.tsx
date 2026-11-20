import { useEffect, useState } from "react";
import { jsonGet } from "@/lib/api/client";
import { nodeRole, setNodeRole, subscribeRole, type NodeRoleView } from "@/lib/role";

/** How often the page reads this node's role. */
const ROLE_POLL_MS = 10_000;

// ADR-049 S7 (ruling D-S7.1): on a worker the dashboard is read-only; this
// banner names the primary and links to its dashboard.
export default function RoleBanner() {
  const [role, setRole] = useState<NodeRoleView | null>(nodeRole());
  useEffect(() => subscribeRole(setRole), []);
  useEffect(() => {
    let stop = false;
    const read = async () => {
      const r = await jsonGet<NodeRoleView>("/api/role").catch(() => null);
      if (!stop && r) setNodeRole(r);
    };
    void read();
    const t = setInterval(() => void read(), ROLE_POLL_MS);
    return () => {
      stop = true;
      clearInterval(t);
    };
  }, []);
  if (!role || role.role !== "worker") return null;
  return (
    <div
      data-role-banner
      className="border-b border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-surface)] px-4 py-2 text-xs text-[var(--color-status-warn)]"
    >
      This node is a worker: the dashboard is read-only here.{" "}
      {role.primary ? (
        role.primary_url ? (
          <>
            Act on the primary,{" "}
            <a className="underline hover:text-[var(--color-nucleus-accent)]" href={role.primary_url}>
              {role.primary}
            </a>
            .
          </>
        ) : (
          <>Act on the primary, {role.primary}.</>
        )
      ) : (
        <>The decider names no primary now.</>
      )}
    </div>
  );
}
