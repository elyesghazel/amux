import { useEffect, useState } from "react";
import type { MemoryAction, MemoryMode, MemoryNotice, PaneId, ReplyResult, Request } from "./protocol";
import { visible } from "./visible";

interface Entry {
  id: string;
  rev: number;
  text: string;
  agent: string;
  source_event: number;
  folder: string;
}

interface MemoryView {
  ok: true;
  mode: MemoryMode;
  available: boolean;
  skipped: number;
  entries: Entry[];
}

const modes: { key: MemoryMode; label: string }[] = [
  { key: "off", label: "Off" },
  { key: "ask", label: "Ask" },
  { key: "automatic", label: "Automatic" },
];

function parse(reply: ReplyResult): MemoryView | string {
  if ("Err" in reply) return visible(reply.Err);
  const payload = reply.Ok as MemoryView | { ok: false; error?: string } | null;
  if (!payload?.ok) return visible(payload?.error ?? "Agent memory is unavailable");
  return payload;
}

/** How many memories are saved, for the sidebar; null when this client may not
 * read them. Asked again when `changed` does. */
export function useMemoryCount(
  request: (req: Request) => Promise<ReplyResult>,
  ready: boolean,
  changed: string,
): number | null {
  const [count, setCount] = useState<number | null>(null);
  useEffect(() => {
    if (!ready) return setCount(null);
    let active = true;
    void request({ op: "memory", action: "list" }).then((reply) => {
      if (!active) return;
      const result = parse(reply);
      setCount(typeof result === "string" || !result.available ? null : result.entries.length);
    });
    return () => { active = false; };
  }, [ready, changed, request]);
  return count;
}

export function MemoryCard({ notice, pane, live, send }: {
  notice: MemoryNotice;
  pane: PaneId;
  live: boolean;
  send(action: MemoryAction): Promise<ReplyResult>;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  async function act(action: "save" | "dismiss" | "undo") {
    setBusy(true);
    setError("");
    const result = parse(await send({ action, pane, id: notice.id }));
    if (typeof result === "string") setError(result);
    setBusy(false);
  }
  return (
    <div className="memory-card done-card" role="status">
      <strong>{notice.state === "offer" ? "Save to memory?" : "Saved to memory"}</strong>
      {notice.state === "offer" && <div>{visible(notice.text)}</div>}
      <div className="done-actions">
        {notice.state === "offer" ? (
          <>
            <button type="button" className="button primary" disabled={!live || busy} onClick={() => void act("save")}>Save</button>
            <button type="button" className="button quiet" disabled={!live || busy} onClick={() => void act("dismiss")}>Dismiss</button>
          </>
        ) : (
          <button type="button" className="button quiet" disabled={!live || busy} onClick={() => void act("undo")}>Undo</button>
        )}
      </div>
      {error && <p className="error">{error}</p>}
    </div>
  );
}

export function MemorySettings({ request, live, sourceTitle, openSource }: {
  request(req: Request): Promise<ReplyResult>;
  live: boolean;
  sourceTitle(agent: string): string | undefined;
  openSource(agent: string, event: number): void;
}) {
  const [view, setView] = useState<MemoryView>();
  const [query, setQuery] = useState("");
  const [editing, setEditing] = useState<Entry | null>(null);
  const [deleting, setDeleting] = useState<string | null>(null);
  const [busy, setBusy] = useState(true);
  const [error, setError] = useState("");

  useEffect(() => {
    if (!live) return;
    let active = true;
    setBusy(true);
    void request({ op: "memory", action: "list" }).then((reply) => {
      if (!active) return;
      const result = parse(reply);
      if (typeof result === "string") setError(result);
      else {
        setError("");
        setView(result);
      }
      setBusy(false);
    });
    return () => { active = false; };
  }, [live, request]);

  async function act(action: MemoryAction) {
    setBusy(true);
    setError("");
    const result = parse(await request({ op: "memory", ...action }));
    if (typeof result === "string") setError(result);
    else {
      setView(result);
      setEditing(null);
      setDeleting(null);
    }
    setBusy(false);
  }

  const able = live && !busy;
  const term = query.trim().toLocaleLowerCase();
  const matches = view?.entries.filter((entry) => [entry.text, entry.folder, entry.agent, sourceTitle(entry.agent) ?? ""]
    .some((value) => value.toLocaleLowerCase().includes(term)));

  return (
    <div className="memory-settings">
      <div className="setting">
        <span>Save memories</span>
        <div className="segmented" role="group" aria-label="Memory mode">
          {modes.map(({ key, label }) => (
            <button
              key={key}
              type="button"
              className={view?.mode === key ? "button primary" : "button"}
              aria-pressed={view?.mode === key}
              disabled={!able || !view?.available || view.mode === key}
              onClick={() => view && void act({ action: "set_mode", mode: key, expect: view.mode })}
            >
              {label}
            </button>
          ))}
        </div>
      </div>
      <p className="muted small">
        Try a short message like “Remember: Use metric units” or “I prefer short commit subjects”.
        Ask offers to save it. Automatic saves it after the turn and offers Undo.
        Saved memories are sent to the provider in future prompts from the same folder.
      </p>
      {!live && <p className="muted small">Connect to manage memory.</p>}
      {view?.available === false && <p className="error">Memory storage is unavailable on this daemon.</p>}
      {error && <p className="error" role="alert">{error}</p>}
      {!!view?.skipped && <p className="error">{view.skipped} memory file(s) could not be read. The daemon log names them.</p>}
      {(view?.available || error) && (
        <div className="memory-search">
          <input type="search" aria-label="Search memory" placeholder="Search memory" value={query} onChange={(e) => setQuery(e.target.value)} />
          <button type="button" className="button" disabled={!able} onClick={() => void act({ action: "list" })}>Refresh</button>
        </div>
      )}
      {matches?.length === 0 && <p className="muted small">{term ? "No matching memories." : "No memories saved."}</p>}
      {matches?.map((entry) => {
        const title = sourceTitle(entry.agent);
        return (
          <article className="memory-entry" key={entry.id}>
            {editing?.id === entry.id ? (
              <form onSubmit={(e) => {
                e.preventDefault();
                if (able && editing.text.trim()) void act({ action: "edit", id: editing.id, rev: editing.rev, text: editing.text });
              }}>
                <input aria-label="Memory text" value={editing.text} onChange={(e) => setEditing({ ...editing, text: e.target.value })} />
                <div className="done-actions">
                  <button type="submit" className="button primary" disabled={!able || !editing.text.trim()}>Save edit</button>
                  <button type="button" className="button quiet" disabled={busy} onClick={() => setEditing(null)}>Cancel</button>
                </div>
              </form>
            ) : <p>{visible(entry.text)}</p>}
            <span className="muted small">Folder <code>{visible(entry.folder)}</code></span>
            <div className="small">
              {title ? (
                <button type="button" className="button quiet" onClick={() => openSource(entry.agent, entry.source_event)}>Source thread · {visible(title)}</button>
              ) : <span className="muted">Source thread <code>{visible(entry.agent)}</code> · closed</span>}
            </div>
            {deleting === entry.id ? (
              <div className="done-actions">
                <button type="button" className="button" disabled={!able} onClick={() => void act({ action: "delete", id: entry.id, rev: entry.rev })}>Delete memory</button>
                <button type="button" className="button quiet" disabled={busy} onClick={() => setDeleting(null)}>Cancel</button>
              </div>
            ) : editing?.id !== entry.id && (
              <div className="done-actions">
                <button type="button" className="button quiet" disabled={!able} onClick={() => { setEditing(entry); setDeleting(null); }}>Edit</button>
                <button type="button" className="button quiet" disabled={!able} onClick={() => { setDeleting(entry.id); setEditing(null); }}>Delete</button>
              </div>
            )}
          </article>
        );
      })}
    </div>
  );
}
