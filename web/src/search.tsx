// Full-text search over the agents' stored history (the daemon's `search`
// request). Snippets are agent text: they are split at the match offsets the
// daemon reports and rendered as React text, never as HTML.

import { type FormEvent, type ReactNode, useEffect, useRef, useState } from "react";
import { providerName, visible } from "./agent";
import { Icon } from "./icons";
import type { ProjectView } from "./model";
import type { ReplyResult, Request, SearchHit, SearchQuery, SearchReply } from "./protocol";

const kindLabel: Record<string, string> = {
  user: "Prompt",
  text: "Reply",
  reasoning: "Reasoning",
  tool_use: "Tool call",
  tool_result: "Tool output",
};

interface Filters {
  mode: "words" | "fts";
  provider: string;
  /** "" (everywhere), "ws:<id>" or "pane:<id>". */
  where: string;
  /** YYYY-MM-DD from date inputs, local days. */
  from: string;
  to: string;
}

const none: Filters = { mode: "words", provider: "", where: "", from: "", to: "" };

/** Local midnight of a YYYY-MM-DD day, in Unix milliseconds. */
function dayStart(day: string, next = false): number | undefined {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(day);
  if (!m) return undefined;
  return new Date(Number(m[1]), Number(m[2]) - 1, Number(m[3]) + (next ? 1 : 0)).getTime();
}

function toQuery(text: string, f: Filters, cursor?: string): SearchQuery {
  const q: SearchQuery = { query: text, mode: f.mode };
  if (f.provider) q.provider = f.provider;
  if (f.where.startsWith("ws:")) q.workspace = f.where.slice(3);
  if (f.where.startsWith("pane:")) q.pane = Number(f.where.slice(5));
  const since = dayStart(f.from);
  const until = dayStart(f.to, true);
  if (since !== undefined) q.since = since;
  if (until !== undefined) q.until = until;
  if (cursor) q.cursor = cursor;
  return q;
}

function failure(result: ReplyResult): string | null {
  if ("Err" in result) return result.Err;
  const reply = result.Ok as Partial<SearchReply> & { error?: string };
  return reply.ok ? null : (reply.error ?? "search failed");
}

/** The snippet as text with the matches in `<mark>`: offsets are UTF-16, like
 * JavaScript strings. */
export function marked(snippet: string, marks: [number, number][]): ReactNode[] {
  const out: ReactNode[] = [];
  let at = 0;
  for (const [start, end] of marks) {
    if (start < at || end <= start || end > snippet.length) continue;
    if (start > at) out.push(visible(snippet.slice(at, start)));
    out.push(<mark key={start}>{visible(snippet.slice(start, end))}</mark>);
    at = end;
  }
  if (at < snippet.length) out.push(visible(snippet.slice(at)));
  return out;
}

function when(ts: number): string {
  const d = new Date(ts);
  const today = new Date();
  const time = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  if (d.toDateString() === today.toDateString()) return time;
  return `${d.toLocaleDateString([], { day: "numeric", month: "short", year: d.getFullYear() === today.getFullYear() ? undefined : "numeric" })} ${time}`;
}

export function SearchView({
  projects,
  live,
  request,
  onJump,
}: {
  projects: ProjectView[];
  live: boolean;
  request(req: Request): Promise<ReplyResult>;
  onJump(hit: SearchHit): void;
}) {
  const [text, setText] = useState("");
  const [filters, setFilters] = useState<Filters>(none);
  const [hits, setHits] = useState<SearchHit[]>([]);
  const [next, setNext] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [searched, setSearched] = useState(false);
  // Only the newest search may fill the list.
  const seq = useRef(0);
  const input = useRef<HTMLInputElement>(null);

  // On a touch screen the field waits for a tap: focus there means the
  // keyboard (102).
  useEffect(() => {
    if (!matchMedia("(pointer: coarse)").matches) input.current?.focus();
  }, []);

  async function run(cursor?: string) {
    const id = ++seq.current;
    if (!text.trim()) {
      setHits([]);
      setNext(null);
      setError(null);
      setSearched(false);
      return;
    }
    setBusy(true);
    const result = await request({ op: "search", ...toQuery(text, filters, cursor) });
    if (id !== seq.current) return;
    setBusy(false);
    setSearched(true);
    const failed = failure(result);
    if (failed) {
      setError(failed);
      if (!cursor) setHits([]);
      setNext(null);
      return;
    }
    const reply = (result as { Ok: SearchReply }).Ok;
    setError(null);
    setHits((old) => (cursor ? old.concat(reply.results) : reply.results));
    setNext(reply.next);
  }

  // Search as you type, a moment after the last key.
  useEffect(() => {
    if (!live) return;
    const timer = setTimeout(() => void run(), 250);
    return () => clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [text, filters, live]);

  function submit(event: FormEvent) {
    event.preventDefault();
    void run();
  }

  const set = (patch: Partial<Filters>) => setFilters((f) => ({ ...f, ...patch }));
  const filtered = filters.provider !== "" || filters.where !== "" || filters.from !== "" || filters.to !== "";

  return (
    <div className="search-view">
      <div className="view-head">
        <span className="view-title">Search</span>
        <span className="faint">Prompts, replies and tool calls of every agent, closed ones too</span>
      </div>
      <form className="search-form" role="search" onSubmit={submit}>
        <div className="search-box">
          <Icon name="search" />
          <input
            ref={input}
            type="search"
            value={text}
            onChange={(e) => setText(e.target.value)}
            placeholder={filters.mode === "fts" ? 'FTS5 query, e.g. "exact phrase" OR word*' : "Words to find"}
            aria-label="Search agent history"
            maxLength={512}
            enterKeyHint="search"
          />
        </div>
        <div className="search-filters">
          <div className="seg" role="group" aria-label="Query syntax">
            <button type="button" aria-pressed={filters.mode === "words"} onClick={() => set({ mode: "words" })}>
              Words
            </button>
            <button
              type="button"
              aria-pressed={filters.mode === "fts"}
              title="SQLite FTS5 syntax: phrases, AND/OR/NOT, NEAR, prefix*"
              onClick={() => set({ mode: "fts" })}
            >
              FTS5
            </button>
          </div>
          <select value={filters.provider} onChange={(e) => set({ provider: e.target.value })} aria-label="Provider">
            <option value="">All providers</option>
            <option value="claude">Claude</option>
            <option value="codex">Codex</option>
            <option value="acp">ACP agents</option>
          </select>
          <select value={filters.where} onChange={(e) => set({ where: e.target.value })} aria-label="Where">
            <option value="">Everywhere</option>
            {projects.flatMap((p) =>
              p.workspaces.map((w) => (
                <optgroup key={w.ws.id} label={w.label}>
                  <option value={`ws:${w.ws.id}`}>All of {w.label}</option>
                  {w.agents
                    .filter((a) => a.pane.agent)
                    .map((a) => (
                      <option key={a.pane.id} value={`pane:${a.pane.id}`}>
                        {a.pane.title}
                      </option>
                    ))}
                </optgroup>
              )),
            )}
          </select>
          <label className="search-date">
            <span className="faint">From</span>
            <input type="date" value={filters.from} max={filters.to || undefined} onChange={(e) => set({ from: e.target.value })} />
          </label>
          <label className="search-date">
            <span className="faint">To</span>
            <input type="date" value={filters.to} min={filters.from || undefined} onChange={(e) => set({ to: e.target.value })} />
          </label>
          {filtered && (
            <button type="button" className="button quiet" onClick={() => setFilters((f) => ({ ...none, mode: f.mode }))}>
              Clear filters
            </button>
          )}
        </div>
      </form>
      {error && <p className="error search-error">{error}</p>}
      <ol className="search-results" aria-busy={busy}>
        {hits.map((hit) => {
          const where = hit.closed ? "closed" : hit.archived ? "archived" : (hit.workspace?.name ?? "");
          const head = (
            <>
              <span className="search-meta">
                <span className="strong search-label">{visible(hit.label)}</span>
                <span className="faint">{visible(where)}</span>
                <span className="faint search-time">{when(hit.ts)}</span>
              </span>
              <span className="search-meta faint">
                {kindLabel[hit.kind] ?? hit.kind} · {providerName(hit.provider)}
              </span>
              <p className="search-snippet">{marked(hit.snippet, hit.marks)}</p>
            </>
          );
          return (
            <li key={`${hit.agent}-${hit.event}`}>
              {hit.pane !== null ? (
                <button
                  type="button"
                  className="search-hit"
                  title={hit.archived ? "Restore this thread and open it at this event" : "Open this event in its pane"}
                  onClick={() => onJump(hit)}
                >
                  {head}
                  {hit.archived && <span className="search-restore">Restore and open</span>}
                </button>
              ) : (
                <div className="search-hit closed" title="This agent's pane is closed">
                  {head}
                </div>
              )}
            </li>
          );
        })}
      </ol>
      {searched && !error && hits.length === 0 && !busy && <p className="empty muted">Nothing found.</p>}
      {!searched && !error && (
        <p className="empty muted">
          {live ? "Type to search what agents were asked, said and ran." : "Not connected."}
        </p>
      )}
      {next && (
        <div className="search-more">
          <button type="button" className="button" disabled={busy || !live} onClick={() => void run(next)}>
            Load more
          </button>
        </div>
      )}
    </div>
  );
}
