// Prompts waiting for the running turn (#80), as cards above the composer:
// edit, remove, reorder, send now (steered into the turn while it runs).
import { useState } from "react";

import { Icon } from "./icons";
import type { AgentMeta, QueueAction, QueuedPrompt, ReplyResult } from "./protocol";
import { sendNowLabel, stepTo } from "./queue";

export function QueueCards({
  agent,
  live,
  act,
}: {
  agent: AgentMeta;
  live: boolean;
  act: (action: QueueAction) => Promise<ReplyResult>;
}) {
  const queue = agent.queue ?? [];
  const [error, setError] = useState<string | null>(null);
  const [working, setWorking] = useState(false);
  if (queue.length === 0) return null;

  async function run(action: QueueAction): Promise<boolean> {
    setWorking(true);
    setError(null);
    const result = await act(action);
    setWorking(false);
    if ("Err" in result) {
      setError(result.Err);
      return false;
    }
    return true;
  }

  const send = sendNowLabel(agent);
  // The daemon refuses a steer into the handoff brief's turn.
  const briefing = agent.busy && agent.brief?.state === "writing";
  return (
    <section className="queue" aria-label="Queued messages">
      <p className="queue-head faint">
        {agent.queue_held
          ? "Queue held after Stop: send one to go on"
          : `${queue.length} queued, sent ${queue.length === 1 ? "when this turn ends" : "one per turn"}`}
      </p>
      <ol className="queue-list">
        {queue.map((item, i) => (
          <QueueCard
            key={item.id}
            item={item}
            first={i === 0}
            up={stepTo(queue, item.id, -1)}
            down={stepTo(queue, item.id, 1)}
            off={!live || working}
            sendOff={briefing}
            send={send}
            run={run}
          />
        ))}
      </ol>
      {error && (
        <p className="error" role="status">
          {error}
        </p>
      )}
    </section>
  );
}

function QueueCard({
  item,
  first,
  up,
  down,
  off,
  sendOff,
  send,
  run,
}: {
  item: QueuedPrompt;
  first: boolean;
  up: number | null;
  down: number | null;
  off: boolean;
  sendOff: boolean;
  send: { label: string; title: string };
  run: (action: QueueAction) => Promise<boolean>;
}) {
  const [editing, setEditing] = useState<string | null>(null);

  if (editing !== null) {
    const save = async () => {
      if (editing.trim() === "") return;
      if (await run({ action: "edit", item: item.id, text: editing })) setEditing(null);
    };
    return (
      <li className="queue-card editing" data-queued={item.id}>
        <textarea
          value={editing}
          rows={Math.min(6, Math.max(2, editing.split("\n").length))}
          onChange={(e) => setEditing(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Escape") {
              e.preventDefault();
              e.stopPropagation();
              setEditing(null);
            } else if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
              e.preventDefault();
              void save();
            }
          }}
          aria-label="Edit queued message"
          autoFocus
        />
        <div className="queue-actions">
          <button type="button" className="button quiet" onClick={() => setEditing(null)}>
            Cancel
          </button>
          <button type="button" className="button" disabled={off || editing.trim() === ""} onClick={() => void save()}>
            Save
          </button>
        </div>
      </li>
    );
  }

  return (
    <li className={first ? "queue-card next" : "queue-card"} data-queued={item.id}>
      <p className="queue-text" title={item.text}>
        {item.text}
      </p>
      <div className="queue-actions">
        <button type="button" className="icon-btn" aria-label="Move up" title="Move up" disabled={off || up === null}
          onClick={() => up !== null && void run({ action: "move", item: item.id, to: up })}>
          <Icon name="chevDown" className="flip" />
        </button>
        <button type="button" className="icon-btn" aria-label="Move down" title="Move down" disabled={off || down === null}
          onClick={() => down !== null && void run({ action: "move", item: item.id, to: down })}>
          <Icon name="chevDown" />
        </button>
        <button type="button" className="icon-btn" aria-label="Edit" title="Edit" disabled={off}
          onClick={() => setEditing(item.text)}>
          <Icon name="pencil" />
        </button>
        <button type="button" className="icon-btn" aria-label="Remove" title="Remove" disabled={off}
          onClick={() => void run({ action: "remove", item: item.id })}>
          <Icon name="x" />
        </button>
        <button type="button" className="button quiet queue-send" title={sendOff ? "Wait for the handoff brief" : send.title} disabled={off || sendOff}
          onClick={() => void run({ action: "send", item: item.id })}>
          {send.label}
        </button>
      </div>
    </li>
  );
}
