// Every agent that is blocked on you, with what it asked, answerable in place.
// Agent panes show each open tool permission request with Allow / Deny /
// Always allow; terminal panes get a reply box and Approve / Deny, which send
// the keys a Claude Code prompt expects.

import { Avatar } from "./sidebar";
import { Children, type FormEvent, type ReactNode, useEffect, useState } from "react";
import { type Answer, PermissionAnswer, PermissionCard, pendingEvent, providerName, resetsAt, visible } from "./agent";
import { type InboxItem } from "./model";
import type { PaneId, ReplyResult, Request } from "./protocol";

export interface InboxActions {
  request(req: Request): Promise<ReplyResult>;
  /** Raw keys for the pane, e.g. Enter or Esc. */
  keys(pane: PaneId, bytes: string): void;
  /** Clear the ring for everyone once you have dealt with it. */
  dismiss(pane: PaneId): void;
  open(pane: PaneId): void;
  /** Answer an agent pane's permission request. */
  answer(pane: PaneId): Answer;
  /** Continue an agent pane's thread on another provider. */
  handoff(pane: PaneId, provider: string): Promise<ReplyResult>;
  /** Resume an agent parked at a usage limit now. */
  resume(pane: PaneId): Promise<ReplyResult>;
}

interface InboxProps {
  items: InboxItem[];
  live: boolean;
  actions: InboxActions;
  children?: ReactNode;
}

export function Inbox({ items, live, actions, children }: InboxProps) {
  if (!items.length && Children.count(children) === 0) {
    return (
      <div className="inbox">
        <p className="empty muted">Nothing needs you right now.</p>
      </div>
    );
  }
  return (
    <div className="inbox">
      <ul>
        {children}
        {items.map((item) => (
          <Ask key={item.pane.id} item={item} live={live} actions={actions} />
        ))}
      </ul>
    </div>
  );
}

/** The `{ok, error}` body the daemon answers requests with. */
function failure(result: ReplyResult): string | null {
  if ("Err" in result) return result.Err;
  const body = result.Ok as { ok?: boolean; error?: string } | null;
  return body && body.ok === false ? (body.error ?? "failed") : null;
}

const SCREEN_LINES = 12;

function Ask({ item, live, actions }: { item: InboxItem; live: boolean; actions: InboxActions }) {
  return item.pane.agent ? (
    <AgentAsk item={item} live={live} actions={actions} />
  ) : (
    <TerminalAsk item={item} live={live} actions={actions} />
  );
}

/** An agent pane: its open permission requests, or what it said last. */
function AgentAsk({ item, live, actions }: { item: InboxItem; live: boolean; actions: InboxActions }) {
  const { pane, wsLabel } = item;
  const pending = pane.agent?.pending ?? [];
  const answer = actions.answer(pane.id);
  const limit = pane.agent?.limit;
  const [error, setError] = useState<string | null>(null);
  const [switching, setSwitching] = useState(false);
  async function handoff(provider: string) {
    setError(null);
    setSwitching(true);
    const failed = failure(await actions.handoff(pane.id, provider));
    setSwitching(false);
    if (failed) setError(failed);
  }
  // Every provider but the limited one (the daemon checks the name).
  const offers = limit ? ["claude", "codex"].filter((p) => p !== limit.provider) : [];
  const when = limit ? resetsAt(limit.resets_at) : "";
  const resumes = limit ? resetsAt(limit.resume_at) : "";
  async function resume() {
    setError(null);
    setSwitching(true);
    const failed = failure(await actions.resume(pane.id));
    setSwitching(false);
    if (failed) setError(failed);
  }
  return (
    <li className="ask needs agent-ask" data-pane={pane.id}>
      <div className="ask-head">
        <Avatar pane={pane} state={limit && pending.length === 0 ? "parked" : "needs"} />
        <span className="title">{pane.title}</span>
        <span className="where muted">{wsLabel}</span>
      </div>
      {pending.length === 0 && !limit && (
        <p className="question">{visible(pane.ring?.message || pane.last_message || "needs you")}</p>
      )}
      {limit && (
        <p className="question">
          Parked at {providerName(limit.provider)}'s usage limit{when ? ` (resets ${when})` : ""}.{" "}
          {resumes ? `perch resumes it ${resumes}.` : "Resume it once the limit has reset."}
        </p>
      )}
      {pending.map((p) => (
        <PermissionCard
          key={p.request_id}
          event={pendingEvent(p)}
          open
          answer={<PermissionAnswer pending={p} live={live} answer={answer} open={() => actions.open(pane.id)} />}
        />
      ))}
      <div className="actions">
        {limit && pending.length === 0 && (
          <button
            type="button"
            className={`button ${resumes ? "quiet" : "primary"}`}
            disabled={!live || switching}
            onClick={() => void resume()}
          >
            Resume now
          </button>
        )}
        {offers.map((p) => (
          <button
            key={p}
            type="button"
            className="button primary"
            disabled={!live || switching}
            onClick={() => void handoff(p)}
          >
            Continue on {providerName(p)}
          </button>
        ))}
        <button type="button" className="button quiet" onClick={() => actions.open(pane.id)}>
          Open
        </button>
        {pending.length === 0 && (
          <button
            type="button"
            className="button quiet"
            disabled={!live}
            title="Clear this from the inbox"
            onClick={() => actions.dismiss(pane.id)}
          >
            Dismiss
          </button>
        )}
      </div>
      {error && <p className="error">{error}</p>}
    </li>
  );
}

function TerminalAsk({ item, live, actions }: { item: InboxItem; live: boolean; actions: InboxActions }) {
  const { pane, wsLabel } = item;
  const [screen, setScreen] = useState<string | null>(null);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const asked = pane.ring?.message || pane.last_message || "needs you";
  const ringKey = `${pane.ring?.at?.secs_since_epoch ?? 0}:${pane.ring?.at?.nanos_since_epoch ?? 0}`;

  // The end of the pane's screen: the prompt and its options, as text.
  useEffect(() => {
    if (!live) return;
    let stop = false;
    const load = async () => {
      const result = await actions.request({ op: "read", pane: pane.id, lines: SCREEN_LINES });
      if (stop || failure(result) || !("Ok" in result)) return;
      const body = result.Ok as { screen?: string };
      setScreen(body.screen?.trimEnd() || null);
    };
    load();
    const timer = window.setInterval(load, 4000);
    return () => {
      stop = true;
      window.clearInterval(timer);
    };
  }, [live, pane.id, ringKey, actions]);

  async function send(event: FormEvent) {
    event.preventDefault();
    if (!text.trim()) return;
    setBusy(true);
    setError(null);
    const result = await actions.request({ op: "send", pane: pane.id, text, enter: true });
    setBusy(false);
    const failed = failure(result);
    if (failed) setError(failed);
    else setText("");
  }

  function key(bytes: string) {
    actions.keys(pane.id, bytes);
    actions.dismiss(pane.id);
  }

  return (
    <li className="ask needs" data-pane={pane.id}>
      <div className="ask-head">
        <Avatar pane={pane} state="needs" />
        <span className="title">{pane.title}</span>
        <span className="where muted">{wsLabel}</span>
      </div>
      <p className="question">{visible(asked)}</p>
      {screen && <pre className="screen">{screen}</pre>}
      <form className="reply" onSubmit={send}>
        <input
          value={text}
          onChange={(event) => setText(event.target.value)}
          placeholder="Reply"
          aria-label={`Reply to ${pane.title}`}
          autoComplete="off"
          enterKeyHint="send"
        />
        <button type="submit" className="button" disabled={busy || !text.trim() || !live}>
          Send
        </button>
      </form>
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
        <button
          type="button"
          className="button quiet"
          disabled={!live}
          title="Clear this from the inbox without answering"
          onClick={() => actions.dismiss(pane.id)}
        >
          Dismiss
        </button>
      </div>
      {error && <p className="error">{error}</p>}
    </li>
  );
}
