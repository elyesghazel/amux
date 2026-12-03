// Every agent in every workspace on one page, the ones that need you first,
// with what each said last. Structured agents also show how full their context
// is, their cost and run time (see meters.tsx); plan progress is not in the
// daemon's state, so it is not shown.

import { Icon } from "./icons";
import { Avatar } from "./sidebar";
import { BypassBadge } from "./modes";
import { inputSummary, quickAllow, visible } from "./agent";
import { type InboxActions } from "./inbox";
import { Meters } from "./meters";
import {
  type Activity,
  type ProjectView,
  activity,
  activityLabel,
  parkedNote,
  basename,
  byUrgency,
  ringTime,
} from "./model";
import type { PaneMeta } from "./protocol";

interface Card {
  pane: PaneMeta;
  activity: Activity;
  where: string;
  parent: string | null;
}

const order: Activity[] = ["needs", "working", "done", "idle", "exited"];

export function overviewCards(projects: ProjectView[]): Card[] {
  return projects
    .flatMap((project) =>
      project.workspaces.flatMap((w) =>
        w.agents.map(({ pane }) => {
          const parent = w.agents.find((a) => a.pane.id === pane.parent)?.pane.title ?? null;
          const where = project.key ? `${project.label} / ${w.label}` : w.label;
          return { pane, activity: activity(pane), where, parent };
        }),
      ),
    )
    .sort((a, b) => byUrgency(a.activity, b.activity) || ringTime(b.pane) - ringTime(a.pane));
}

interface OverviewProps {
  projects: ProjectView[];
  live: boolean;
  actions: InboxActions;
}

export function Overview({ projects, live, actions }: OverviewProps) {
  const cards = overviewCards(projects);
  if (!cards.length) {
    return (
      <div className="overview">
        <p className="empty muted">No agents yet.</p>
      </div>
    );
  }
  const groups = order
    .map((a) => ({ activity: a, cards: cards.filter((c) => c.activity === a) }))
    .filter((g) => g.cards.length);
  return (
    <div className="overview">
      <div className="view-head">
        <span className="view-title">All agents</span>
        <span className="ov-counts">
          {groups.map((group) => (
            <span key={group.activity} className={`ov-count ${group.activity}`}>
              <span className="sd" aria-hidden="true" />
              {activityLabel[group.activity]}
              <b>{group.cards.length}</b>
            </span>
          ))}
        </span>
        <span className="spacer" />
        <span className="faint ov-order">Needs you first</span>
      </div>
      <ul className="ov-grid">
        {groups.flatMap((group) =>
          group.cards.map((card) => <AgentCard key={card.pane.id} card={card} live={live} actions={actions} />),
        )}
      </ul>
    </div>
  );
}

function AgentCard({ card, live, actions }: { card: Card; live: boolean; actions: InboxActions }) {
  const { pane } = card;
  const message = pane.ring?.message || pane.last_message;
  const details = [
    pane.branch ? `on ${pane.branch}` : null,
    // The folder, unless the workspace is already named after it.
    pane.cwd && !card.where.endsWith(basename(pane.cwd)) ? basename(pane.cwd) : null,
    card.parent ? `sub-agent of ${card.parent}` : null,
    pane.exited !== null ? `exit ${pane.exited}` : null,
  ].filter(Boolean);

  function key(bytes: string) {
    actions.keys(pane.id, bytes);
    actions.dismiss(pane.id);
  }

  return (
    <li className={`agent-card ${card.activity}`} data-pane={pane.id}>
      <button type="button" className="card-head" onClick={() => actions.open(pane.id)}>
        <Avatar pane={pane} state={card.activity} />
        <span className="title">{pane.title}</span>
        <BypassBadge mode={pane.agent?.permission_mode} />
        <span className="faint">{pane.agent ? "chat" : "terminal"}</span>
        <span className="state">{activityLabel[card.activity]}</span>
      </button>
      <p className="where muted">
        <Icon name="branch" />
        <span>{card.where}</span>
      </p>
      {message ? <p className="message">{visible(message)}</p> : <p className="message muted">No message yet.</p>}
      {details.length > 0 && <p className="details muted">{details.join(" · ")}</p>}
      {pane.agent && <Meters agent={pane.agent} className="m-card" />}
      {(card.activity === "needs" || card.activity === "parked") && pane.agent && (
        <AgentActions pane={pane} live={live} actions={actions} />
      )}
      {card.activity === "needs" && !pane.agent && (
        <div className="actions">
          <button
            type="button"
            className="button primary"
            disabled={!live}
            title="Press Enter in the pane: accepts the highlighted option"
            onClick={() => key("\r")}
          >
            Approve
          </button>
          <button
            type="button"
            className="button deny"
            disabled={!live}
            title="Press Esc in the pane: declines and stops the agent"
            onClick={() => key("\x1b")}
          >
            Deny
          </button>
          <button type="button" className="button quiet" onClick={() => actions.open(pane.id)}>
            Open
          </button>
        </div>
      )}
    </li>
  );
}

/** Allow or deny an agent pane's oldest open request without opening it.
 * Allow only when the line above shows the whole input. */
function AgentActions({ pane, live, actions }: { pane: PaneMeta; live: boolean; actions: InboxActions }) {
  const first = pane.agent?.pending[0];
  const answer = actions.answer(pane.id);
  const allow = first !== undefined && quickAllow(first);
  const parked = !first && pane.agent?.limit ? parkedNote(pane) : "";
  return (
    <>
      {parked && <p className="asked muted">{parked}</p>}
      {first && (
        <p className="asked">
          <span className="tool-name">{visible(first.tool_name)}</span> <code>{inputSummary(first.input, first.tool_name)}</code>
        </p>
      )}
      <div className="actions">
        {first && allow && (
          <button
            type="button"
            className="button primary"
            disabled={!live}
            title={`Allow ${visible(first.tool_name)}`}
            onClick={() => void answer(first, "allow")}
          >
            Allow
          </button>
        )}
        {first && (
          <button type="button" className="button deny" disabled={!live} onClick={() => void answer(first, "deny")}>
            Deny
          </button>
        )}
        {parked && (
          <button type="button" className="button quiet" disabled={!live} onClick={() => void actions.resume(pane.id)}>
            Resume now
          </button>
        )}
        <button
          type="button"
          className={`button ${first && !allow ? "primary" : "quiet"}`}
          onClick={() => actions.open(pane.id)}
        >
          {first && !allow ? "Open to review" : "Open"}
        </button>
      </div>
    </>
  );
}
