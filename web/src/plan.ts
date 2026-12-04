// The agent's todo list (#46), from `AgentMeta.plan`. Its text is the
// agent's own: shown as text, never as markup or links.

import type { AgentPlan, AgentPlanItem } from "./protocol";

export interface PlanSummary {
  done: number;
  total: number;
  /** The item in progress, else the next one to do. */
  current: AgentPlanItem | null;
  /** What the collapsed panel says about it. */
  line: string;
}

export function planSummary(plan: AgentPlan): PlanSummary {
  const total = plan.items.length;
  const done = plan.items.filter((i) => i.status === "completed").length;
  const current =
    plan.items.find((i) => i.status === "in_progress") ?? plan.items.find((i) => i.status === "pending") ?? null;
  const line = current
    ? current.status === "in_progress"
      ? (current.active ?? current.text)
      : `Next: ${current.text}`
    : total > 0
      ? "All done"
      : "";
  return { done, total, current, line };
}
