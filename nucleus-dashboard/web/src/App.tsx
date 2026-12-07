import { useState, useEffect } from "react";
import { Routes, Route, NavLink, useLocation } from "react-router-dom";
import {
  LayoutDashboard,
  MessageSquare,
  Boxes,
  Sparkles,
  Bell,
  BookOpen,
  Database,
  Newspaper,
  FolderLock,
  Activity,
  Gauge,
  ListChecks,
  ShieldCheck,
  BellDot,
  KeyRound,
  AppWindow,
  Menu,
  X,
  type LucideIcon,
} from "lucide-react";
import StatusPage from "./pages/StatusPage";
import HomePage from "./pages/HomePage";
import NewsPage from "./pages/NewsPage";
import SkillsPage from "./pages/SkillsPage";
import DiaryPage from "./pages/DiaryPage";
import RemindersPage from "./pages/RemindersPage";
import AgentsPage from "./pages/AgentsPage";
import VaultPage from "./pages/VaultPage";
import ChatPage from "./pages/ChatPage";
import DocumentsPage from "./pages/DocumentsPage";
import UsagePage from "./pages/UsagePage";
import TasksPage from "./pages/TasksPage";
import OperatorPage from "./pages/OperatorPage";
import NeedsYouPage from "./pages/NeedsYouPage";
import LoginsPage from "./pages/LoginsPage";
import LocalPage from "./pages/LocalPage";
import { useFetch, usePolling } from "./lib/hooks";
import { getLocalPages, getNeedsYou, localPagePath, type LocalPageView } from "./lib/api";
import { badgeText, waitingCount } from "./lib/needsYou";
import { ErrorBoundary } from "./components/ErrorBoundary";
import UnlockPanel from "./components/UnlockPanel";

type RouteEntry = {
  path: string;
  label: string;
  icon: LucideIcon;
  group: SidebarGroup;
  impl: "scaffolded" | "pending";
};

/** The sidebar's groups, in order: what the operator uses every day, what
 *  he manages, and what he watches. */
export type SidebarGroup = "daily" | "manage" | "observability";
export const SIDEBAR_GROUPS: readonly SidebarGroup[] = ["daily", "manage", "observability"];

// ADR-015 — sidebar route inventory, in sidebar order within each group.
// Icons mirror the Iconize convention from ADR-014.
const HOME_PATH = "/";
const STATUS_PATH = "/status";

export const ROUTES: RouteEntry[] = [
  { path: HOME_PATH,    label: "home", icon: LayoutDashboard, group: "daily",         impl: "scaffolded" },
  { path: "/needs-you", label: "Blocked", icon: BellDot,         group: "daily",         impl: "scaffolded" },
  { path: "/chat",      label: "chat",      icon: MessageSquare,   group: "daily",         impl: "scaffolded" },
  { path: "/operator", label: "operator access", icon: ShieldCheck,     group: "daily",         impl: "scaffolded" },
  { path: "/documents", label: "documents", icon: FolderLock,      group: "daily",         impl: "scaffolded" },
  { path: "/news",      label: "news",      icon: Newspaper,       group: "daily",         impl: "scaffolded" },
  { path: "/reminders", label: "reminders", icon: Bell,            group: "manage",        impl: "scaffolded" },
  { path: "/skills",    label: "skills",    icon: Sparkles,        group: "manage",        impl: "scaffolded" },
  { path: "/vault",     label: "vault",     icon: Database,        group: "manage",        impl: "scaffolded" },
  { path: "/logins",    label: "logins",    icon: KeyRound,        group: "manage",        impl: "scaffolded" },
  { path: STATUS_PATH,   label: "status",    icon: Activity,        group: "observability", impl: "scaffolded" },
  { path: "/agents",    label: "agents",    icon: Boxes,           group: "observability", impl: "scaffolded" },
  { path: "/tasks",     label: "tasks",     icon: ListChecks,      group: "observability", impl: "scaffolded" },
  { path: "/diary",     label: "diary",     icon: BookOpen,        group: "observability", impl: "scaffolded" },
  { path: "/usage",     label: "usage",     icon: Gauge,           group: "observability", impl: "scaffolded" },
];

function PendingPage({ label, Icon }: { label: string; Icon: LucideIcon }) {
  return (
    <div className="p-10">
      <div className="flex items-center gap-3 text-[var(--color-nucleus-faint)]">
        <Icon size={20} strokeWidth={1.5} />
        <span className="text-base">
          [{label}] <span className="text-[var(--color-nucleus-accent)]">▸</span> not yet ported
        </span>
      </div>
      <div className="mt-2 text-sm text-[var(--color-nucleus-faint)] opacity-70">
        ADR-015 Phase 1 — lands in a subsequent commit on this branch.
      </div>
    </div>
  );
}

export default function App() {
  const [navOpen, setNavOpen] = useState(false);
  const location = useLocation();
  // ADR-046: the count of what waits on the operator, always visible in the
  // sidebar and the top bar.
  const needsYou = usePolling((signal?: AbortSignal) => getNeedsYou(signal), NEEDS_YOU_POLL_MS);
  const waiting = waitingCount(needsYou.data);
  // ADR-053: the operator's local pages, after the built-in ones.
  const localPages = useFetch((signal) => getLocalPages(signal));
  const available = (localPages.data ?? []).filter((p) => p.available);

  // Close the mobile drawer whenever the route changes.
  useEffect(() => {
    setNavOpen(false);
  }, [location.pathname]);

  return (
    <div className="flex h-full">
      {/* Backdrop — mobile only, dismisses the drawer on tap. */}
      {navOpen && (
        <div
          className="fixed inset-0 z-40 bg-black/60 md:hidden"
          onClick={() => setNavOpen(false)}
          aria-hidden
        />
      )}
      <Sidebar open={navOpen} onClose={() => setNavOpen(false)} waiting={waiting} localPages={available} />
      <main className="flex min-w-0 flex-1 flex-col overflow-hidden">
        <TopBar onMenuToggle={() => setNavOpen((v) => !v)} navOpen={navOpen} waiting={waiting} localPages={localPages.data ?? []} />
        <div className="flex-1 overflow-auto">
          {/* Keyed by pathname so navigating away from a crashed page
              auto-resets the boundary; sidebar/topbar stay alive. */}
          <ErrorBoundary key={location.pathname}>
            <Routes>
              <Route path={HOME_PATH} element={<HomePage />} />
              <Route path={STATUS_PATH} element={<StatusPage />} />
              <Route path="/news" element={<NewsPage />} />
              <Route path="/skills" element={<SkillsPage />} />
              <Route path="/diary" element={<DiaryPage />} />
              <Route path="/reminders" element={<RemindersPage />} />
              <Route path="/tasks" element={<TasksPage />} />
              <Route path="/operator" element={<OperatorPage />} />
              <Route path="/needs-you" element={<NeedsYouPage />} />
              <Route path="/logins" element={<LoginsPage />} />
              <Route path="/agents" element={<AgentsPage />} />
              <Route path="/vault" element={<VaultPage />} />
              <Route path="/vault/:tab" element={<VaultPage />} />
              <Route path="/chat" element={<ChatPage />} />
              <Route path="/documents" element={<DocumentsPage />} />
              <Route path="/usage" element={<UsagePage />} />
              <Route path={localPagePath(":slug")} element={<LocalPage />} />
              {ROUTES.filter((r) => r.impl === "pending").map((r) => (
                <Route key={r.path} path={r.path} element={<PendingPage label={r.label} Icon={r.icon} />} />
              ))}
            </Routes>
          </ErrorBoundary>
        </div>
      </main>
      <UnlockPanel />
    </div>
  );
}

/** How often the always-visible "Blocked" count refreshes. */
const NEEDS_YOU_POLL_MS = 60_000;

function Sidebar({
  open,
  onClose,
  waiting,
  localPages,
}: {
  open: boolean;
  onClose: () => void;
  waiting: number;
  localPages: LocalPageView[];
}) {

  return (
    <nav
      className={[
        "flex w-60 shrink-0 flex-col border-r border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-surface)]",
        // Mobile: off-canvas drawer slid in from the left. Desktop (md+):
        // a static column in normal flow, always visible.
        "fixed inset-y-0 left-0 z-50 transition-transform duration-200 ease-out md:static md:z-auto md:translate-x-0",
        open ? "translate-x-0" : "-translate-x-full",
      ].join(" ")}
    >
      <div className="flex items-center justify-between border-b border-[var(--color-nucleus-border)] px-4 py-4">
        <div>
          <div className="text-base tracking-wide">
            [<span className="text-[var(--color-nucleus-accent)]">nucleus</span>]
          </div>
          <div className="mt-0.5 text-xs text-[var(--color-nucleus-faint)]">
            operator dashboard
          </div>
        </div>
        <button
          onClick={onClose}
          aria-label="close menu"
          className="md:hidden text-[var(--color-nucleus-faint)] hover:text-[var(--color-nucleus-accent)]"
        >
          <X size={18} strokeWidth={1.75} />
        </button>
      </div>

      <div className="flex-1 overflow-y-auto px-2 py-4">
        {SIDEBAR_GROUPS.map((g, i) => (
          <div key={g}>
            {i > 0 && <div className="my-4 border-t border-[var(--color-nucleus-border)]" />}
            <SidebarSection label={g} items={ROUTES.filter((r) => r.group === g)} onNavigate={onClose} waiting={waiting} />
          </div>
        ))}
        <LocalPagesNav pages={localPages} onNavigate={onClose} />
      </div>

      <div className="border-t border-[var(--color-nucleus-border)] px-4 py-3 text-xs text-[var(--color-nucleus-faint)]">
        <div className="flex items-center gap-2">
          <span className="inline-block h-1.5 w-1.5 rounded-full bg-[var(--color-status-ok)]" />
          <span>ADR-015 · scaffold</span>
        </div>
      </div>
    </nav>
  );
}

/** The class of a sidebar link. */
function navLinkClass({ isActive }: { isActive: boolean }, pending = false): string {
  return [
    "group flex items-center gap-2.5 rounded px-2 py-1.5 text-sm transition-colors",
    isActive
      ? "bg-[color-mix(in_srgb,var(--color-nucleus-accent)_12%,transparent)] text-[var(--color-nucleus-accent)]"
      : "text-[var(--color-nucleus-text)] hover:bg-[var(--color-nucleus-bg)] hover:text-[var(--color-nucleus-accent)]",
    pending ? "opacity-55" : "",
  ].join(" ");
}

/** The available local pages (ADR-053), after the built-in groups; nothing
 *  when there are none. */
export function LocalPagesNav({ pages, onNavigate }: { pages: LocalPageView[]; onNavigate: () => void }) {
  if (pages.length === 0) return null;
  return (
    <div>
      <div className="my-4 border-t border-[var(--color-nucleus-border)]" />
      <div className="mb-1.5 px-2 text-[10px] uppercase tracking-widest text-[var(--color-nucleus-faint)] opacity-70">
        local
      </div>
      <ul className="space-y-0.5">
        {pages.map((p) => (
          <li key={p.slug}>
            <NavLink to={localPagePath(p.slug)} onClick={onNavigate} className={(s) => navLinkClass(s)}>
              <AppWindow size={15} strokeWidth={1.75} className="shrink-0" />
              <span className="truncate">{p.title}</span>
            </NavLink>
          </li>
        ))}
      </ul>
    </div>
  );
}

function SidebarSection({
  label,
  items,
  onNavigate,
  waiting,
}: {
  label: string;
  items: RouteEntry[];
  onNavigate: () => void;
  waiting: number;
}) {
  return (
    <div>
      <div className="mb-1.5 px-2 text-[10px] uppercase tracking-widest text-[var(--color-nucleus-faint)] opacity-70">
        {label}
      </div>
      <ul className="space-y-0.5">
        {items.map((r) => (
          <li key={r.path}>
            <NavLink
              to={r.path}
              end={r.path === HOME_PATH}
              onClick={onNavigate}
              className={(s) => navLinkClass(s, r.impl === "pending")}
            >
              <r.icon size={15} strokeWidth={1.75} className="shrink-0" />
              <span>{r.label}</span>
              {r.path === "/needs-you" && badgeText(waiting) && (
                <span className="ml-auto rounded-full bg-[var(--color-status-warn)] px-1.5 text-[10px] leading-4 text-[var(--color-nucleus-bg)]">
                  {badgeText(waiting)}
                </span>
              )}
              {r.impl === "pending" && (
                <span className="ml-auto text-[10px] text-[var(--color-nucleus-faint)] opacity-70">soon</span>
              )}
            </NavLink>
          </li>
        ))}
      </ul>
    </div>
  );
}

function TopBar({
  onMenuToggle,
  navOpen,
  waiting,
  localPages,
}: {
  onMenuToggle: () => void;
  navOpen: boolean;
  waiting: number;
  localPages: LocalPageView[];
}) {
  const location = useLocation();
  const localSlug = location.pathname.startsWith(localPagePath("")) ? location.pathname.slice(localPagePath("").length) : null;
  const current = localSlug !== null
    ? { icon: AppWindow, label: localPages.find((p) => p.slug === localSlug)?.title || localSlug }
    : ROUTES.filter((r) => (r.path === HOME_PATH ? location.pathname === HOME_PATH : location.pathname.startsWith(r.path))).sort((a,b)=>b.path.length-a.path.length)[0];
  const Icon = current?.icon ?? LayoutDashboard;

  return (
    <header className="flex shrink-0 items-center justify-between border-b border-[var(--color-nucleus-border)] px-4 py-3 md:px-5">
      <div className="flex min-w-0 items-center gap-2 text-sm">
        <button
          onClick={onMenuToggle}
          aria-label="toggle menu"
          aria-expanded={navOpen}
          className="md:hidden text-[var(--color-nucleus-faint)] hover:text-[var(--color-nucleus-accent)]"
        >
          <Menu size={18} strokeWidth={1.75} />
        </button>
        {/* [nucleus] / prefix — hidden on the narrowest screens to leave room. */}
        <span className="hidden items-center gap-2 sm:flex">
          <span className="text-[var(--color-nucleus-faint)]">[</span>
          <span className="text-[var(--color-nucleus-accent)]">nucleus</span>
          <span className="text-[var(--color-nucleus-faint)]">]</span>
          <span className="text-[var(--color-nucleus-faint)]">/</span>
        </span>
        <span className="flex min-w-0 items-center gap-1.5 text-[var(--color-nucleus-text)]">
          <Icon size={14} strokeWidth={1.75} className="shrink-0" />
          <span className="truncate">{current?.label ?? "home"}</span>
        </span>
      </div>

      <div className="flex items-center gap-4 text-xs text-[var(--color-nucleus-faint)]">
        {badgeText(waiting) && (
          <NavLink
            to="/needs-you"
            className="flex items-center gap-1.5 text-[var(--color-status-warn)] hover:text-[var(--color-nucleus-accent)]"
          >
            <BellDot size={12} strokeWidth={2} />
            <span>{badgeText(waiting)} need you</span>
          </NavLink>
        )}
        <ConnectionPill />
      </div>
    </header>
  );
}

function ConnectionPill() {
  return (
    <div className="flex items-center gap-1.5">
      <Activity size={12} strokeWidth={2} className="text-[var(--color-status-ok)]" />
      <span>connected</span>
    </div>
  );
}
