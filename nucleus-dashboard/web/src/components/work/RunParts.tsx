import type { StatusKind } from "@/components/StatusPill";
import type { WorkRun, WorkRunView } from "@/lib/api";
import {
  dependsLabel,
  gateLine,
  itemStateKind,
  nodeLabel,
  recordedLabel,
  resolveItems,
  resultModeLabel,
  shortSha,
} from "@/lib/work";
import { Field } from "./parts";

// The run's parts (ADR-049 P12): the plan's items with their node, runner,
// model, state, attempts and build status; the join (integration commit,
// conflicts and their resolve items); the gates with the commit each is
// about; the result; why the run is not merged by code; and the reviews.
//
// Every text from a lead, a builder, a reviewer or the repository (item
// titles, conflicted paths, review findings, errors) is rendered as a
// plain text node: never Markdown, never a link, never an option.

const TONE: Record<StatusKind, string> = {
  ok: "text-[var(--color-status-ok)]",
  warn: "text-[var(--color-status-warn)]",
  down: "text-[var(--color-status-down)]",
  idle: "text-[var(--color-nucleus-faint)]",
};

const ROW = "rounded border border-[var(--color-nucleus-border)] bg-[var(--color-nucleus-bg)] px-3 py-1.5";
const FAINT = "text-[var(--color-nucleus-faint)]";
const TEXT = "text-[var(--color-nucleus-text)]";

export default function RunParts({ run, view }: { run: Pick<WorkRun, "plan_result_mode" | "approved_version" | "plan_version">; view: WorkRunView }) {
  const { items, integration, gates, merge_blockers, reviews } = view;
  const mode = integration?.result_mode ?? run.plan_result_mode;
  const conflicted = items.filter((i) => i.conflict_files.length + i.conflict_more > 0);
  const resolves = resolveItems(items);

  return (
    <>
      <Field label={`plan v${run.approved_version ?? run.plan_version} · ${items.length} item${items.length === 1 ? "" : "s"} · result mode ${mode ? resultModeLabel(mode) : "not set"}`}>
        <div className={`mb-1.5 text-[10px] ${FAINT}`} data-lead>
          lead: runner {recordedLabel(view.lead_runner)} · model {recordedLabel(view.lead_model)}
        </div>
        {view.windowless_restriction && <div className={FAINT}>{view.windowless_restriction}</div>}
        {view.usage_wait && (
          // ADR-049 C5: the usage guard holds a session of this run (a
          // code-owned text; no WhatsApp notice is sent for it).
          <div className="mb-1.5 text-[10px] text-[var(--color-nucleus-accent)]" data-usage-wait>
            {view.usage_wait}
            {view.usage_wait_since && <span className={FAINT}> · since {view.usage_wait_since}</span>}
          </div>
        )}
        {items.length === 0 ? (
          <span className={FAINT}>no items yet</span>
        ) : (
          <ul className="space-y-1.5" data-run-items>
            {items.map((i) => (
              <li key={i.seq} className={ROW} data-item={i.seq}>
                <div className="flex flex-wrap items-baseline gap-x-2">
                  <code className={FAINT}>#{i.seq}</code>
                  <span className={`min-w-0 flex-1 whitespace-pre-wrap break-words ${TEXT}`} data-literal>
                    {i.title}
                  </span>
                  <span className={`whitespace-nowrap ${TONE[itemStateKind(i.state)]}`} data-item-state>
                    {i.state}
                  </span>
                </div>
                <div className={`mt-0.5 flex flex-wrap gap-x-3 gap-y-0.5 text-[10px] ${FAINT}`}>
                  <span>{i.kind === "plan" ? i.level : `${i.kind} · ${i.level}`}</span>
                  <span>{dependsLabel(i)}</span>
                  <span data-item-node>node {nodeLabel(i.node)}</span>
                  <span>runner {recordedLabel(i.runner)}</span>
                  <span>model {recordedLabel(i.model)}</span>
                  <span>
                    {i.attempts} attempt{i.attempts === 1 ? "" : "s"}
                  </span>
                  {i.build_status && <span>build {i.build_status}</span>}
                  {i.head_sha && <span>commit {shortSha(i.head_sha)}</span>}
                  {i.join_sha && <span>joined at {shortSha(i.join_sha)}</span>}
                </div>
                {i.error && <div className={`mt-0.5 whitespace-pre-wrap break-words ${TONE.down}`}>{i.error}</div>}
              </li>
            ))}
          </ul>
        )}
      </Field>

      {integration && (
        <Field label="join">
          <div className={`space-y-1 ${FAINT}`}>
            <div>
              integration commit <code className={TEXT}>{shortSha(integration.integration_sha)}</code>
              {integration.fix_rounds > 0 && <span> · {integration.fix_rounds} fix round{integration.fix_rounds === 1 ? "" : "s"}</span>}
            </div>
            {conflicted.map((i) => (
              <div key={i.seq} className={ROW} data-conflict={i.seq}>
                <div className={TONE.warn}>
                  item #{i.seq} conflicted with {shortSha(i.conflict_sha)} in {i.conflict_files.length + i.conflict_more} file
                  {i.conflict_files.length + i.conflict_more === 1 ? "" : "s"}
                </div>
                <ul className={`mt-0.5 ${TEXT}`}>
                  {i.conflict_files.map((f, k) => (
                    <li key={k} className="break-all font-mono [font-variant-ligatures:none]">
                      {f}
                    </li>
                  ))}
                </ul>
                {i.conflict_more > 0 && <div className={FAINT}>and {i.conflict_more} more</div>}
              </div>
            ))}
            {resolves.map((r) => (
              <div key={r.seq} data-resolve={r.seq}>
                resolve item #{r.seq}: <span className={TONE[itemStateKind(r.state)]}>{r.state}</span>
              </div>
            ))}
          </div>
        </Field>
      )}

      {gates.length > 0 && (
        <Field label="gates">
          <ul className="space-y-0.5" data-gates>
            {gates.map((g) => {
              const line = gateLine(g);
              return (
                <li key={g.name} className="flex flex-wrap gap-x-2" data-gate={g.name}>
                  <span className={`w-36 shrink-0 ${TEXT}`}>{line.label}</span>
                  <span className={TONE[line.kind]}>{line.state}</span>
                  <span className={FAINT}>
                    on <code>{shortSha(g.sha)}</code>
                  </span>
                </li>
              );
            })}
          </ul>
        </Field>
      )}

      {integration && (integration.result_applied || integration.merged_sha || integration.pushed_sha) && (
        <Field label="result">
          <div className={`flex flex-wrap gap-x-4 gap-y-0.5 ${FAINT}`} data-result>
            {integration.result_applied && <span>published as {resultModeLabel(integration.result_applied)}</span>}
            {integration.branch && (
              <span>
                branch <code className={TEXT}>{integration.branch}</code>
              </span>
            )}
            {integration.pushed_sha && (
              <span>
                pushed <code className={TEXT}>{shortSha(integration.pushed_sha)}</code>
              </span>
            )}
            {integration.merged_sha && (
              <span className={TONE.ok}>
                merged <code>{shortSha(integration.merged_sha)}</code>
              </span>
            )}
            {integration.pr_url && (
              <a href={integration.pr_url} target="_blank" rel="noreferrer" className="break-all text-[var(--color-nucleus-accent)] hover:underline">
                {integration.pr_url}
              </a>
            )}
          </div>
        </Field>
      )}

      {merge_blockers.length > 0 && (
        <Field label="not merged by code">
          <ul className={`list-inside list-disc ${TONE.warn}`} data-merge-blockers>
            {merge_blockers.map((b, k) => (
              <li key={k} className="break-words">
                {b}
              </li>
            ))}
          </ul>
        </Field>
      )}

      {reviews.length > 0 && (
        <Field label={`reviews (${reviews.length})`}>
          <ul className="space-y-1.5">
            {reviews.map((r, k) => (
              <li key={k} className={ROW} data-review>
                <div className={`text-[10px] ${FAINT}`}>
                  {shortSha(r.sha)} · {r.task_id === "one-shot" ? "independent" : "reviewer"} · runner {recordedLabel(r.runner)} ·{" "}
                  <span className={r.high > 0 ? TONE.down : TONE.ok}>{r.high} high</span>
                </div>
                {r.findings.length === 0 ? (
                  <div className={FAINT}>no findings</div>
                ) : (
                  <ul className="mt-0.5 space-y-0.5">
                    {r.findings.map((f, n) => (
                      <li key={n} className="whitespace-pre-wrap break-words" data-literal>
                        <span className={f.severity === "high" ? TONE.down : f.severity === "medium" ? TONE.warn : FAINT}>{f.severity}</span>{" "}
                        <code className={FAINT}>
                          {f.file}
                          {f.line !== null ? `:${f.line}` : ""}
                        </code>{" "}
                        <span className={TEXT}>{f.summary}</span>
                      </li>
                    ))}
                  </ul>
                )}
              </li>
            ))}
          </ul>
        </Field>
      )}
    </>
  );
}
