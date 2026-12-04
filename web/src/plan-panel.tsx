// The plan panel (#46): the agent's todo list next to its chat. Docked as a
// column when the pane is wide enough, else a one-line bar over the top of
// the chat that opens into the list.

import { useId, useState } from "react";
import { providerName } from "./agent";
import { Icon } from "./icons";
import { planSummary } from "./plan";
import type { AgentMeta, AgentPlanItem } from "./protocol";
import { visible } from "./visible";

const statusLabel = { pending: "to do", in_progress: "in progress", completed: "done" } as const;

function Item({ item }: { item: AgentPlanItem }) {
  const text = visible(item.status === "in_progress" && item.active ? item.active : item.text);
  return (
    <li className={`plan-item ${item.status}`}>
      <span className="plan-mark" aria-hidden="true">
        {item.status === "completed" ? <Icon name="check" /> : null}
      </span>
      <span className="plan-text">
        {text}
        <span className="sr">, {statusLabel[item.status]}</span>
      </span>
    </li>
  );
}

export function PlanPanel({ agent }: { agent: AgentMeta }) {
  const [open, setOpen] = useState(false);
  const body = useId();
  const plan = agent.plan;
  if (!plan || plan.items.length === 0) return null;
  const { done, total, line } = planSummary(plan);
  const at = new Date(plan.updated_ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  const from = plan.provider !== agent.provider ? `${providerName(plan.provider)}'s plan · ` : "";
  return (
    <aside className={`plan-panel${open ? " open" : ""}`} aria-label="Agent plan">
      {/* Docked, the list is always shown: a heading takes the toggle's place
          (CSS shows one of the two, so only one is focusable or read). */}
      <h2 className="plan-head plan-docked-head">
        <span className="plan-title">Plan</span>
        <span className="plan-count" title={`${done} of ${total} done`}>
          {done}/{total}
        </span>
      </h2>
      <button type="button" className="plan-head plan-toggle" aria-expanded={open} aria-controls={body}
        onClick={() => setOpen(!open)}>
        <span className="plan-title">Plan</span>
        <span className="plan-count" title={`${done} of ${total} done`}>
          {done}/{total}
        </span>
        <span className="plan-line">{visible(line)}</span>
        <span className="plan-chevron" aria-hidden="true">
          <Icon name={open ? "minus" : "plus"} />
        </span>
      </button>
      <div className="plan-body" id={body}>
        <div className="plan-progress" aria-hidden="true">
          <span style={{ width: `${(done / total) * 100}%` }} />
        </div>
        <ol className="plan-list">
          {plan.items.map((item, i) => (
            <Item key={i} item={item} />
          ))}
        </ol>
        {plan.explanation && <p className="plan-note">{visible(plan.explanation)}</p>}
        <p className="plan-meta faint">
          {from}updated {at}
        </p>
      </div>
    </aside>
  );
}
