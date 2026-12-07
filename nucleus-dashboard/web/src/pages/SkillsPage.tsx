import { useState, type ReactNode } from "react";
import { useSearchParams } from "react-router-dom";
import { RefreshCw, User, GitBranch, Globe, Archive, Sparkles } from "lucide-react";
import PageShell from "@/components/PageShell";
import Tabs from "@/components/Tabs";
import SkillRow from "@/components/skills/SkillRow";
import OutcomePanel, { type Outcome } from "@/components/skills/OutcomePanel";
import SuggestionsSection from "@/components/skills/SuggestionsSection";
import AutoEditsSection from "@/components/skills/AutoEditsSection";
import { autoEditFocus } from "@/lib/focus";
import SectionHeader from "@/components/SectionHeader";
import { useFetch } from "@/lib/hooks";
import {
  archiveSkill,
  deleteSkill,
  getSkillLibrary,
  moveSkill,
  restoreSkill,
  SkillActionError,
  type Skill,
  type SkillActionResp,
  type SkillLibrary,
} from "@/lib/api";
import {
  type ActionKind,
  describeResult,
  isArchiveTier,
  isMutableTier,
  tierLabel,
  recordHealthText,
} from "@/lib/skills";

type TabValue = Exclude<keyof SkillLibrary, "record">;

export default function SkillsPage() {
  const skills = useFetch(getSkillLibrary);
  const [params] = useSearchParams();
  const autoEdit = autoEditFocus(params);
  const [tab, setTab] = useState<TabValue>("personal");
  const [busy, setBusy] = useState(false);
  const [outcome, setOutcome] = useState<Outcome | null>(null);

  const shown = skills.data?.[tab] ?? [];

  const onAction = async (kind: ActionKind, skill: Skill) => {
    setBusy(true);
    setOutcome(null);
    try {
      const resp = await send(kind, skill);
      setOutcome(describeResult(resp));
      skills.refetch();
    } catch (e) {
      if (e instanceof SkillActionError) {
        setOutcome({ kind: "error", lines: [e.message], reminders: e.reminders });
      } else {
        setOutcome({ kind: "error", lines: [String(e)], reminders: [] });
      }
      // The listing may be stale (the reason for a refusal); reload it.
      skills.refetch();
    } finally {
      setBusy(false);
    }
  };

  const tabIcon = (Icon: typeof User, text: string): ReactNode => (
    <span className="flex items-center gap-1.5">
      <Icon size={12} strokeWidth={1.75} />
      {text}
    </span>
  );

  return (
    <PageShell
      title={
        <>
          skills <span className="text-[var(--color-nucleus-faint)]">/ procedural memory</span>
        </>
      }
      actions={
        <button
          onClick={skills.refetch}
          className="flex items-center gap-1.5 rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-surface)] px-2.5 py-1 text-xs text-[var(--color-nucleus-faint)] hover:text-[var(--color-nucleus-accent)]"
        >
          <RefreshCw size={12} strokeWidth={1.75} />
          refresh
        </button>
      }
    >
      <SuggestionsSection onLibraryChanged={skills.refetch} />
      <AutoEditsSection focus={autoEdit} kind="skill" />

      <SectionHeader label="library" />
      <Tabs
        tabs={[
          { value: "personal" as TabValue, label: tabIcon(User, "private"), count: skills.data?.personal.length ?? null },
          { value: "repo" as TabValue, label: tabIcon(GitBranch, "repo"), count: skills.data?.repo.length ?? null },
          { value: "global" as TabValue, label: tabIcon(Globe, "global"), count: skills.data?.global.length ?? null },
          { value: "archived" as TabValue, label: tabIcon(Archive, "archived"), count: skills.data?.archived.length ?? null },
        ]}
        value={tab}
        onChange={setTab}
      />

      <TierHint tab={tab} />
      {recordHealthText(skills.data?.record ?? null) && (
        <p className="mb-4 text-xs text-[var(--color-nucleus-faint)]">
          record of use: {recordHealthText(skills.data?.record ?? null)}
        </p>
      )}

      {busy && <div className="mb-3 text-xs text-[var(--color-nucleus-faint)]">working…</div>}
      {outcome && <OutcomePanel outcome={outcome} onDismiss={() => setOutcome(null)} />}

      {skills.error ? (
        <div className="rounded border border-[var(--color-status-down)] bg-[var(--color-nucleus-surface)] px-3 py-2 text-sm text-[var(--color-status-down)]">
          {skills.error}
        </div>
      ) : !skills.data ? (
        <div className="text-sm text-[var(--color-nucleus-faint)]">fetching…</div>
      ) : shown.length === 0 ? (
        <EmptyTier tab={tab} />
      ) : (
        <ul className="space-y-2">
          {shown.map((s) => (
            <li key={`${s.tier}/${s.dir_name}`}>
              <SkillRow skill={s} busy={busy} onAction={onAction} />
            </li>
          ))}
        </ul>
      )}
    </PageShell>
  );
}

/** Dispatch one row action to its endpoint. Tier narrowing mirrors
 *  `skillActions`: move/archive for active mutable tiers, restore/delete
 *  for archive tiers. */
function send(kind: ActionKind, skill: Skill): Promise<SkillActionResp> {
  const dir_name = skill.dir_name;
  if ((kind === "move" || kind === "archive") && isMutableTier(skill.tier)) {
    return kind === "move"
      ? moveSkill({ dir_name, from: skill.tier })
      : archiveSkill({ dir_name, tier: skill.tier });
  }
  if ((kind === "restore" || kind === "delete") && isArchiveTier(skill.tier)) {
    return kind === "restore"
      ? restoreSkill({ dir_name, tier: skill.tier })
      : deleteSkill({ dir_name, tier: skill.tier });
  }
  return Promise.reject(new Error(`${kind} is not available for ${tierLabel(skill.tier)} skills`));
}

const PRECEDENCE =
  "When two active tiers hold a skill with the same name, Claude Code loads one copy: global first, then repo, then private.";

function TierHint({ tab }: { tab: TabValue }) {
  let text: ReactNode;
  switch (tab) {
    case "personal":
      text = (
        <>
          Operator-private skills at <code>.nucleus/.claude/skills/</code>. Gitignored in this
          repository; <code>.nucleus</code> is a separate local git repository, and dashboard
          changes here are committed there. Loaded only into Nucleus sessions, which add the
          directory with <code>--add-dir</code>. {PRECEDENCE}
        </>
      );
      break;
    case "repo":
      text = (
        <>
          Committed skills at <code>.claude/skills/</code>. Loaded in every session started in
          this repository and published with it, so they must not contain operator-identifying
          values. Read-only here: change them with git. {PRECEDENCE}
        </>
      );
      break;
    case "global":
      text = (
        <>
          Skills at <code>~/.claude/skills/</code>. Loaded in every Claude Code session on this
          machine, in any project. Not under version control. Symlinked entries are installed by
          another tool and are read-only here. {PRECEDENCE}
        </>
      );
      break;
    case "archived":
      text = (
        <>
          Archived skills are not loaded. The private archive is{" "}
          <code>.nucleus/.claude/skills/.archive/</code> and is kept in the <code>.nucleus</code>{" "}
          git history. The global archive is <code>~/.claude/skills-archive/</code> and is not
          under version control, so deleting from it is permanent.
        </>
      );
      break;
  }
  return <p className="mb-4 text-xs leading-relaxed text-[var(--color-nucleus-faint)]">{text}</p>;
}

function EmptyTier({ tab }: { tab: TabValue }) {
  const createAt: Partial<Record<TabValue, string>> = {
    personal: ".nucleus/.claude/skills/<name>",
    repo: ".claude/skills/<name>",
    global: "~/.claude/skills/<name>",
  };
  const at = createAt[tab];
  return (
    <div className="flex items-center gap-3 rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-surface)] px-4 py-6 text-sm text-[var(--color-nucleus-faint)]">
      <Sparkles size={14} strokeWidth={1.75} className="text-[var(--color-nucleus-accent)]" />
      {at ? (
        <div>
          No {tab === "personal" ? "private" : tab} skills yet. Author one with{" "}
          <code className="rounded border border-[var(--color-nucleus-border)] px-1 py-px">
            /skill-creator create &lt;name&gt; at {at}
          </code>{" "}
          (see Rule 11).
        </div>
      ) : (
        <div>No archived skills.</div>
      )}
    </div>
  );
}
