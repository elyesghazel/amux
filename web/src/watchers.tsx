import { type FormEvent, useEffect, useRef, useState } from "react";

import { visible } from "./agent";
import type { PaneId, ReplyResult, Request, WatcherItem, WatcherMeta, WatcherSource, WatcherSpec } from "./protocol";

const sources = {
  github_issues: "GitHub issues",
  github_review_comments: "GitHub review comments",
  github_ci: "GitHub CI failures",
  mail: "Maildir",
  webhook: "Webhook",
  mcp: "Remote tasks (MCP connector)",
  schedule: "Schedule",
  files: "File changes",
} satisfies Record<WatcherSource["type"], string>;

type WatcherRequest = (req: Request) => Promise<ReplyResult>;

function result<T>(reply: ReplyResult): T | string {
  if ("Err" in reply) return reply.Err;
  const body = reply.Ok as { ok?: boolean; error?: string } | null;
  return body?.ok ? body as T : body?.error ?? "Request failed";
}

function newSource(type: WatcherSource["type"]): WatcherSource {
  switch (type) {
    case "github_issues":
    case "github_review_comments":
    case "github_ci":
      return { type, repo: "" };
    case "mail":
    case "files":
      return { type, dir: "" };
    case "schedule":
      return { type, cron: "0 9 * * *" };
    case "webhook":
    case "mcp":
      return { type };
  }
}

function blank(preset: string): WatcherSpec {
  return {
    rev: 0,
    name: "",
    enabled: false,
    source: newSource("github_issues"),
    filter: { authors: [], labels: [] },
    action: { preset, cwd: "", prompt: "", worktree: false },
    gate: "ask",
    limits: { max_concurrent: 1, max_minutes: 60, max_subagents: 3 },
    result: { kind: "none", review: true },
  };
}

export function waitingWatcherItems(watchers: WatcherMeta[] | null) {
  return (watchers ?? []).flatMap((watcher) =>
    watcher.items.flatMap((item) =>
      item.status === "pending" || item.status === "review" ? [{ watcher, item, status: item.status }] : [],
    ),
  ).sort((a, b) => b.item.created_ms - a.item.created_ms);
}

export function WatcherApproval({
  watcher, item, status, live, request, open,
}: ReturnType<typeof waitingWatcherItems>[number] & {
  live: boolean;
  request: WatcherRequest;
  open(pane: PaneId): void;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const review = status === "review";
  const pane = item.pane;
  const [expanded, setExpanded] = useState(false);
  const [detail, setDetail] = useState<WatcherItem | null>(null);
  const [loading, setLoading] = useState(false);
  async function reveal(opened: boolean) {
    setExpanded(opened);
    if (!opened || detail || loading || !live) return;
    setLoading(true);
    setError("");
    const answer = result<{ item: WatcherItem }>(await request({ op: "watcher_item_get", item: item.id }));
    if (typeof answer === "string") setError(answer);
    else if (answer.item.status === status) setDetail(answer.item);
    else setError("This item is no longer waiting for that answer.");
    setLoading(false);
  }
  async function decide(approve: boolean) {
    setBusy(true);
    setError("");
    const answer = result(await request({ op: "watcher_decide", item: item.id, status, approve }));
    if (typeof answer === "string") setError(answer);
    setBusy(false);
  }
  return (
    <li className="ask needs watcher-approval">
      <div className="ask-head">
        <span className="title">{visible(watcher.name)}</span>
        <span className="where muted">{review ? "Ready to publish" : "Ready to run"}</span>
      </div>
      <p className="question">{visible(item.title)}{item.author && <> · {visible(item.author)}</>}</p>
      {review && item.commit && <p><code>{visible(item.branch ?? "")} · {item.commit.slice(0, 12)}</code></p>}
      <details onToggle={(event) => void reveal(event.currentTarget.open)}>
        <summary>{review ? "View result" : "View full prompt"}</summary>
        {loading && <p className="muted" role="status">Loading…</p>}
        {detail && <pre className="watcher-text">{visible(review ? detail.summary ?? "No summary" : detail.prompt)}</pre>}
      </details>
      <div className="actions">
        <button type="button" className="button primary" disabled={!live || busy || !expanded || !detail}
          onClick={() => void decide(true)}>
          {review ? (watcher.result.kind === "pr" ? "Publish pull request" : "Post comment") : "Approve run"}
        </button>
        <button type="button" className="button deny" disabled={!live || busy} onClick={() => void decide(false)}>
          {review ? "Skip publishing" : "Reject"}
        </button>
        {pane !== undefined && (
          <button type="button" className="button quiet" onClick={() => open(pane)}>
            Open agent
          </button>
        )}
      </div>
      {error && <p className="error" role="alert">{visible(error)}</p>}
    </li>
  );
}

/** What the sidebar asked for: the empty form, or the one-sentence draft. */
export type WatcherCreate = "form" | "describe";

export function Watchers({ watchers, presets, live, request, open, only, create, onCreated }: {
  watchers: WatcherMeta[];
  presets: string[];
  live: boolean;
  request: WatcherRequest;
  open(pane: PaneId): void;
  /** One watcher's detail: just its card, items open. null: none (a
   * schedule's detail), keeping only an open form or secret. */
  only?: number | null;
  create?: WatcherCreate | null;
  onCreated?(): void;
}) {
  const [editing, setEditing] = useState<WatcherSpec | null>(null);
  const [description, setDescription] = useState("");
  const [drafting, setDrafting] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [missing, setMissing] = useState<string[]>([]);
  const [hook, setHook] = useState<{ path: string; secret: string } | null>(null);

  const typed = useRef(false);
  useEffect(() => {
    typed.current = false;
  }, [editing]);

  useEffect(() => {
    if (!create) return;
    onCreated?.();
    // A form with something in it stays; an untouched empty one gives way.
    const filled = editing
      ? typed.current || editing.id !== undefined || editing.name !== ""
      : drafting && description.trim() !== "";
    if (filled) return;
    setError("");
    setMissing([]);
    if (create === "describe") {
      setEditing(null);
      setDrafting(true);
    } else {
      setDrafting(false);
      setEditing(blank(presets[0] ?? ""));
    }
    // Only a new request opens a form.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [create]);

  async function draft(event: FormEvent) {
    event.preventDefault();
    setBusy(true);
    setError("");
    const answer = result<{ watcher: WatcherSpec; missing: string[] }>(
      await request({ op: "watcher_draft", text: description.trim() }),
    );
    if (typeof answer === "string") setError(answer);
    else {
      setEditing(answer.watcher);
      setMissing(answer.missing);
      setDrafting(false);
      setDescription("");
    }
    setBusy(false);
  }

  async function act(req: Request) {
    setError("");
    setBusy(true);
    const answer = result<{ hook?: string; secret?: string }>(await request(req));
    setBusy(false);
    if (typeof answer === "string") {
      setError(answer);
      return;
    }
    if (req.op === "watcher_save") {
      setEditing(null);
      if (answer.hook && answer.secret) setHook({ path: answer.hook, secret: answer.secret });
    }
  }

  async function edit(watcher: WatcherMeta) {
    setError("");
    setMissing([]);
    if (!watcher.prompt_clipped) {
      setEditing(watcher);
      return;
    }
    setBusy(true);
    const answer = result<{ watcher: WatcherSpec }>(await request({ op: "watcher_get", id: watcher.id }));
    setBusy(false);
    if (typeof answer === "string") setError(answer);
    else setEditing(answer.watcher);
  }

  const idle = live && !busy && !editing && !drafting;
  const shown = only === undefined ? watchers : watchers.filter((watcher) => watcher.id === only);
  return (
    <section className="watchers" aria-label="Watchers" onInput={() => { typed.current = true; }}
      hidden={only === null && !editing && !drafting && !hook && !error}>
      {only === undefined && <div className="sched-bar watcher-bar">
        <h2>Watchers</h2>
        <div className="actions">
          <button type="button" className="button quiet" disabled={!idle} onClick={() => {
            setError("");
            setDrafting(true);
          }}>Describe a watcher</button>
          <button type="button" className="button primary" disabled={!idle} onClick={() => {
            setError("");
            setMissing([]);
            setEditing(blank(presets[0] ?? ""));
          }}>New watcher</button>
        </div>
      </div>}
      {drafting && (
        <form className="sched-form" onSubmit={(event) => void draft(event)}>
          <label>What should trigger an agent?
            <textarea required rows={3} maxLength={8192} value={description}
              onChange={(event) => setDescription(event.target.value)} />
          </label>
          <div className="actions">
            <button type="submit" className="button primary" disabled={!live || busy || !description.trim()}>
              Create draft
            </button>
            <button type="button" className="button quiet" disabled={busy} onClick={() => setDrafting(false)}>Cancel</button>
          </div>
        </form>
      )}
      {editing && (
        <WatcherForm initial={editing} presets={presets} missing={missing} disabled={!live || busy}
          save={(watcher, new_secret) => void act({ op: "watcher_save", watcher, new_secret })}
          cancel={() => { setEditing(null); setError(""); }} />
      )}
      {error && <p className="error" role="alert">{visible(error)}</p>}
      {hook && (
        <div className="sched-card">
          <p>Copy this webhook secret now. It appears only once.</p>
          <p><code>{hook.path}</code></p>
          <pre className="watcher-text">{hook.secret}</pre>
          <button type="button" className="button quiet" onClick={() => setHook(null)}>Hide secret</button>
        </div>
      )}
      {only === undefined && shown.length === 0 && !editing && !drafting && <p className="muted">No watchers yet.</p>}
      <ul className="sched-list">
        {shown.map((watcher) => (
          <WatcherCard key={watcher.id} watcher={watcher} disabled={!idle} act={act} detail={only === watcher.id}
            edit={() => void edit(watcher)} open={open} />
        ))}
      </ul>
    </section>
  );
}

function WatcherCard({ watcher, disabled, act, edit, open, detail }: {
  watcher: WatcherMeta;
  detail: boolean;
  disabled: boolean;
  act(req: Request): Promise<void>;
  edit(): void;
  open(pane: PaneId): void;
}) {
  const [confirm, setConfirm] = useState(false);
  const { id, rev, source } = watcher;
  return (
    <li className={`sched-card${watcher.enabled ? "" : " off"}`}>
      <div className="sched-head">
        <span className="title">{visible(watcher.name)}</span>
        <label className="switch">
          <input type="checkbox" checked={watcher.enabled} disabled={disabled}
            onChange={(event) => void act({ op: "watcher_enable", id, rev, enabled: event.target.checked })} />
          Enabled
        </label>
      </div>
      <p className="watcher-text">{sources[source.type]}{"repo" in source && <> · {source.repo}</>}</p>
      {watcher.last_poll !== undefined && <p className="muted">Last checked {new Date(watcher.last_poll).toLocaleString()}</p>}
      {watcher.ignored > 0 && <p className="muted">{watcher.ignored} ignored · {visible(watcher.last_ignored ?? "")}</p>}
      {watcher.error && <p className="error">{visible(watcher.error)}</p>}
      <div className="actions">
        <button type="button" className="button quiet" disabled={disabled} onClick={edit}>Edit</button>
        {"repo" in source || source.type === "mail" || source.type === "files" ? (
          <button type="button" className="button quiet" disabled={disabled || !watcher.enabled}
            onClick={() => void act({ op: "watcher_poll", id })}>Check now</button>
        ) : null}
        {confirm ? (
          <>
            <button type="button" className="button deny" disabled={disabled} onClick={() => {
              void act({ op: "watcher_delete", id, rev });
              setConfirm(false);
            }}>Confirm delete</button>
            <button type="button" className="button quiet" onClick={() => setConfirm(false)}>Cancel</button>
          </>
        ) : <button type="button" className="button quiet" disabled={disabled} onClick={() => setConfirm(true)}>Delete</button>}
      </div>
      {watcher.items.length > 0 && (
        <details open={detail || undefined}>
          <summary>Recent items</summary>
          <ul className="runs">
            {watcher.items.map((item) => <RecentItem key={item.id} item={item} open={open} />)}
          </ul>
        </details>
      )}
    </li>
  );
}

function RecentItem({ item, open }: { item: WatcherItem; open(pane: PaneId): void }) {
  const title = visible(item.title);
  const pane = item.pane;
  return (
    <li className="watcher-text">
      {pane === undefined ? title : <button type="button" onClick={() => open(pane)}>{title} ↗</button>}
      <span className="muted"> · {item.status.replaceAll("_", " ")}{item.reason && ` · ${visible(item.reason)}`}</span>
      {item.result_url?.startsWith("https://github.com/") && (
        <> · <a href={item.result_url} target="_blank" rel="noreferrer">View on GitHub</a></>
      )}
    </li>
  );
}

function WatcherForm({ initial, presets, missing, disabled, save, cancel }: {
  initial: WatcherSpec;
  presets: string[];
  missing: string[];
  disabled: boolean;
  save(spec: WatcherSpec, newSecret: boolean): void;
  cancel(): void;
}) {
  const [spec, setSpec] = useState<WatcherSpec>(() => {
    const { id, rev, name, source, filter, action, gate, limits, result, enabled, interval_secs } = initial;
    return { id, rev, name, source, filter, action, gate, limits, result, enabled, interval_secs };
  });
  const [authors, setAuthors] = useState(initial.filter.authors.join(", "));
  const [labels, setLabels] = useState(initial.filter.labels.join(", "));
  const [newSecret, setNewSecret] = useState(false);
  const { source, action, limits, result: output } = spec;
  const github = "repo" in source;
  const canPoll = github || source.type === "mail" || source.type === "files";
  const asksFirst = (type: WatcherSource["type"]) =>
    type === "mail" || type === "github_issues" || type === "github_review_comments" || type === "mcp";
  const update = (patch: Partial<WatcherSpec>) => setSpec((current) => ({ ...current, ...patch }));
  const tokens = (text: string) => text.split(",").map((part) => part.trim()).filter(Boolean);

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    save({
      ...spec,
      interval_secs: canPoll ? spec.interval_secs : undefined,
      filter: { authors: github || source.type === "mail" ? tokens(authors) : [],
        labels: source.type === "github_issues" ? tokens(labels) : [], contains: spec.filter.contains },
    }, newSecret);
  }

  return (
    <form className="sched-form" onSubmit={submit}>
      {missing.length > 0 && <p className="muted">{visible(missing.join(" · "))}</p>}
      <div className="sched-row">
        <label className="grow">Name
          <input required maxLength={80} value={spec.name} onChange={(event) => update({ name: event.target.value })} />
        </label>
        <label>Source
          <select value={source.type} onChange={(event) => {
            const type = event.target.value as WatcherSource["type"];
            setNewSecret(false);
            update({ source: newSource(type), gate: asksFirst(type) ? "ask" : spec.gate,
              result: { kind: "none", review: true } });
          }}>
            {Object.entries(sources).map(([value, name]) => <option key={value} value={value}>{name}</option>)}
          </select>
        </label>
      </div>
      {github && <label>Repository
        <input required placeholder="owner/repo" value={source.repo}
          onChange={(event) => update({ source: { ...source, repo: event.target.value } })} />
      </label>}
      {"dir" in source && <label>{source.type === "mail" ? "Maildir path" : "Folder to watch"}
        <input required value={source.dir} placeholder="/srv/project"
          onChange={(event) => update({ source: { ...source, dir: event.target.value } })} />
      </label>}
      {source.type === "files" && <label>File pattern
        <input value={source.pattern ?? ""} placeholder="*.md"
          onChange={(event) => update({ source: { ...source, pattern: event.target.value || undefined } })} />
      </label>}
      {source.type === "schedule" && <label>Cron expression
        <input required value={source.cron} onChange={(event) => update({ source: { ...source, cron: event.target.value } })} />
      </label>}
      {source.type === "mcp" && <p className="muted">
        Tasks from Claude web or ChatGPT signed in with <code>perch connector link</code>. The task text goes
        where the prompt has {"{{body}}"}; every task waits for your approval.
      </p>}
      {source.type === "webhook" && initial.source.type === "webhook" && initial.id !== undefined && (
        <label className="check"><input type="checkbox" checked={newSecret} onChange={(event) => setNewSecret(event.target.checked)} />
          Rotate webhook secret
        </label>
      )}
      {(github || source.type === "mail") && <label>Allowed {github ? "GitHub logins" : "mail addresses"} (comma-separated)
        <input required value={authors} onChange={(event) => setAuthors(event.target.value)} />
      </label>}
      <div className="sched-row">
        {source.type === "github_issues" && <label>Required labels (comma-separated)
          <input value={labels} onChange={(event) => setLabels(event.target.value)} />
        </label>}
        <label>Text filter
          <input value={spec.filter.contains ?? ""} onChange={(event) =>
            update({ filter: { ...spec.filter, contains: event.target.value || undefined } })} />
        </label>
        {canPoll && <label>Poll interval (seconds)
          <input type="number" min={1} max={86400} value={spec.interval_secs ?? ""} placeholder="Source default"
            onChange={(event) => update({ interval_secs: event.target.valueAsNumber || undefined })} />
        </label>}
      </div>
      <div className="sched-row">
        <label>Agent preset
          <select required value={action.preset} onChange={(event) => update({ action: { ...action, preset: event.target.value } })}>
            <option value="">Choose a preset</option>
            {Array.from(new Set([...presets, action.preset])).filter(Boolean).map((preset) =>
              <option key={preset}>{preset}</option>)}
          </select>
        </label>
        <label className="grow">Working folder
          <input required value={action.cwd} placeholder="/srv/project"
            onChange={(event) => update({ action: { ...action, cwd: event.target.value } })} />
        </label>
      </div>
      <label>Prompt template
        <textarea required rows={4} value={action.prompt}
          onChange={(event) => update({ action: { ...action, prompt: event.target.value } })} />
      </label>
      <p className="muted">Fields <code>{"{{title}}, {{body}}, {{author}}, {{url}}, {{number}}"}</code></p>
      <label className="check"><input type="checkbox" checked={action.worktree}
        disabled={output.kind === "pr"} onChange={(event) => update({ action: { ...action, worktree: event.target.checked } })} />
        New worktree for each item
      </label>
      <div className="sched-row">
        <label>Start
          <select value={spec.gate} onChange={(event) => update({ gate: event.target.value as WatcherSpec["gate"] })}>
            <option value="ask">Ask in inbox</option>
            <option value="auto" disabled={asksFirst(source.type)}>Start automatically</option>
          </select>
        </label>
        <label>Result
          <select value={output.kind} onChange={(event) => {
            const kind = event.target.value as WatcherSpec["result"]["kind"];
            update({ result: { ...output, kind }, action: { ...action, worktree: kind === "pr" || action.worktree } });
          }}>
            <option value="none">Keep in perch</option>
            <option value="notify">Notify</option>
            {(source.type === "github_issues" || source.type === "github_review_comments") && (
              <option value="comment">Post GitHub comment</option>
            )}
            {github && <option value="pr">Open pull request</option>}
          </select>
        </label>
      </div>
      {(output.kind === "comment" || output.kind === "pr") && <label className="check">
        <input type="checkbox" checked={output.review} onChange={(event) => update({ result: { ...output, review: event.target.checked } })} />
        Ask before publishing
      </label>}
      <div className="sched-row">
        <label>Concurrent runs
          <input required type="number" min={1} max={5} value={limits.max_concurrent || ""}
            onChange={(event) => update({ limits: { ...limits, max_concurrent: event.target.valueAsNumber || 0 } })} />
        </label>
        <label>Minutes per run
          <input required type="number" min={1} max={1440} value={limits.max_minutes || ""}
            onChange={(event) => update({ limits: { ...limits, max_minutes: event.target.valueAsNumber || 0 } })} />
        </label>
        <label>Sub-agents per run
          <input required type="number" min={0} max={50} value={limits.max_subagents}
            onChange={(event) => update({ limits: { ...limits, max_subagents: event.target.valueAsNumber } })} />
        </label>
        <label>Cost limit (US cents, Claude)
          <input type="number" min={1} value={limits.max_cost_cents ?? ""} placeholder="No limit"
            onChange={(event) => update({ limits: { ...limits, max_cost_cents: event.target.valueAsNumber || undefined } })} />
        </label>
      </div>
      <p className="muted">
        Claude gets the cost limit and a limit of 0 sub-agents at launch. Its cost is an estimate that a
        running turn can overshoot. A higher sub-agent limit stops the run once it is passed.
      </p>
      <label className="check"><input type="checkbox" checked={spec.enabled}
        onChange={(event) => update({ enabled: event.target.checked })} /> Enabled</label>
      <div className="actions">
        <button type="submit" className="button primary" disabled={disabled}>Save watcher</button>
        <button type="button" className="button quiet" disabled={disabled} onClick={cancel}>Cancel</button>
      </div>
    </form>
  );
}
