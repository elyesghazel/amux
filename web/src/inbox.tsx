// Every agent that is blocked on you, with what it asked.

import { type InboxItem } from "./model";
import type { PaneId } from "./protocol";

interface InboxProps {
  items: InboxItem[];
  onOpen(pane: PaneId): void;
}

export function Inbox({ items, onOpen }: InboxProps) {
  if (!items.length) {
    return (
      <div className="inbox">
        <p className="empty muted">Nothing needs you right now.</p>
      </div>
    );
  }
  return (
    <div className="inbox">
      <ul>
        {items.map(({ pane, wsLabel }) => (
          <li key={pane.id} className="ask needs">
            <div className="ask-head">
              <span className="dot" aria-hidden="true" />
              <span className="title">{pane.title}</span>
              <span className="where muted">{wsLabel}</span>
            </div>
            <p className="question">{pane.ring?.message || pane.last_message || "needs you"}</p>
            <div className="actions">
              <button type="button" className="button" onClick={() => onOpen(pane.id)}>
                Open
              </button>
            </div>
          </li>
        ))}
      </ul>
    </div>
  );
}
