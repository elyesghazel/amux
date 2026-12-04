// Commit, push and open a PR from the diff panel (#83).
import { useCallback, useEffect, useRef, useState } from "react";
import type { ReplyResult, Request } from "./protocol";
import { safeUrl, unpushed as hasUnpushed } from "./ship-parse";

export interface WorkspaceGit {
  ok: boolean;
  error?: string;
  trusted: boolean;
  branch: string | null;
  remote: string | null;
  base: string | null;
  upstream_sha: string | null;
  ahead: number | null;
  behind: number | null;
  /** Remote-only commits a lease push would drop, as of the last fetch. */
  behind_commits: string[];
  staged: string[];
  untracked: string[];
  untracked_count: number;
  changed: number;
  draft_message: string;
  pr_title: string;
  pr_body: string;
}

export interface PrInfo {
  number: number;
  url: string;
  state: string;
  draft: boolean;
  checks: "pass" | "fail" | "pending" | "none";
  passed: number;
  failed: number;
  pending: number;
}

interface Answer {
  ok: boolean;
  error?: string;
  output?: string;
  rejected?: boolean;
  url?: string;
  hash?: string;
  subject?: string;
  pr?: PrInfo | null;
}

function answer(result: ReplyResult): Answer {
  if ("Err" in result) return { ok: false, error: result.Err };
  return result.Ok as Answer;
}


const checksLabel: Record<PrInfo["checks"], string> = {
  pass: "checks passed",
  fail: "checks failed",
  pending: "checks running",
  none: "no checks",
};

/** The PR number and a checks dot, for the sidebar and the ship bar. */
export function PrBadge({ pr }: { pr: PrInfo }) {
  const merged = pr.state === "MERGED";
  const closed = pr.state === "CLOSED";
  const label = `PR #${pr.number} ${merged ? "merged" : closed ? "closed" : pr.draft ? "draft" : "open"}, ${checksLabel[pr.checks]}`;
  return (
    <span className={`pr-badge ${merged || closed ? "done" : pr.checks}`} title={label} aria-label={label}>
      <span className="pr-dot" aria-hidden="true" />#{pr.number}
    </span>
  );
}

export function ShipBar({
  ws,
  live,
  version,
  request,
  onChanged,
  onPr,
}: {
  ws: number;
  live: boolean;
  /** Bumped when the diff reloads, so the staged list follows it. */
  version: number;
  request(req: Request): Promise<ReplyResult>;
  onChanged(): void;
  onPr?(ws: number, pr: PrInfo | null): void;
}) {
  const [git, setGit] = useState<WorkspaceGit | null>(null);
  const [message, setMessage] = useState("");
  const editedRef = useRef(false);
  const setEdited = (v: boolean) => {
    editedRef.current = v;
  };
  const [all, setAll] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [output, setOutput] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const [rejected, setRejected] = useState(false);
  const [confirmLease, setConfirmLease] = useState(false);
  const [pr, setPr] = useState<PrInfo | null | undefined>(undefined);
  const [prForm, setPrForm] = useState<{ title: string; body: string; base: string; draft: boolean } | null>(null);
  const seq = useRef(0);

  const load = useCallback(async () => {
    const id = ++seq.current;
    const a = answer(await request({ op: "workspace_git", ws }));
    if (id !== seq.current) return;
    if (!a.ok) {
      setGit(null);
      setLoadError(a.error ?? "no git state");
      return;
    }
    const g = a as unknown as WorkspaceGit;
    setGit(g);
    setLoadError(null);
    if (!editedRef.current) setMessage(g.draft_message);
    if (g.staged.length > 0) setAll(false);
  }, [request, ws]);

  const loadPr = useCallback(async () => {
    const a = answer(await request({ op: "workspace_pr", ws }));
    if (!a.ok) return;
    const found = a.pr && safeUrl(a.pr.url) ? a.pr : null;
    setPr(found);
    onPr?.(ws, found);
  }, [request, ws, onPr]);

  useEffect(() => {
    editedRef.current = false;
    setPr(undefined);
    setPrForm(null);
    setOutput(null);
    setNote(null);
    setRejected(false);
  }, [ws]);

  useEffect(() => {
    if (live) void load();
  }, [live, load, version]);

  useEffect(() => {
    if (live && git?.trusted && git.upstream_sha) void loadPr();
  }, [live, git?.trusted, git?.upstream_sha, loadPr]);

  async function run(req: Request, done: (a: Answer) => void) {
    setBusy(true);
    setError(null);
    setOutput(null);
    setNote(null);
    const a = answer(await request(req));
    setBusy(false);
    if (!a.ok) {
      setError(a.error ?? "failed");
      if (a.output) setOutput(a.output);
    } else done(a);
    await load();
  }

  if (!git) return loadError ? <p className="dp-err">{loadError}</p> : null;
  const canCommit = git.trusted && live && !busy && !!message.trim() && (all ? git.changed > 0 : git.staged.length > 0);
  const unpushed = hasUnpushed(git.upstream_sha, git.ahead);
  const canPush = git.trusted && live && !busy && !!git.branch && !!git.remote && unpushed;
  const prUrl = safeUrl(pr?.url);

  return (
    <section className="ship" aria-label="Commit and push">
      <div className="ship-h">
        <span className="mono" title={git.branch ?? "detached HEAD"}>{git.branch ?? "detached HEAD"}</span>
        {git.upstream_sha && (
          <span className="faint">
            {git.ahead ? `${git.ahead} to push` : "pushed"}
            {git.behind ? ` · ${git.behind} behind` : ""}
          </span>
        )}
        {git.branch && git.remote && !git.upstream_sha && <span className="faint">not on {git.remote} yet</span>}
        <span className="spacer" />
        {pr && prUrl && (
          <a href={prUrl} target="_blank" rel="noopener noreferrer" className="ship-pr">
            <PrBadge pr={pr} />
          </a>
        )}
      </div>
      {!git.trusted && <p className="faint">Trust this folder in perch to commit or push: its hooks and remotes run as you.</p>}
      <form
        className="ship-form"
        onSubmit={(e) => {
          e.preventDefault();
          if (!canCommit) return;
          void run({ op: "workspace_commit", ws, message, ...(all ? { all: true } : {}) }, (a) => {
            setNote(`Committed ${a.hash?.slice(0, 7) ?? ""} ${a.subject ?? ""}`.trim());
            setMessage("");
            setEdited(false);
          }).then(onChanged);
        }}
      >
        <textarea
          rows={2}
          maxLength={65536}
          aria-label="Commit message"
          placeholder="Commit message"
          value={message}
          disabled={!git.trusted}
          onChange={(e) => {
            setMessage(e.target.value);
            setEdited(true);
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) e.currentTarget.form?.requestSubmit();
          }}
        />
        <div className="ship-row">
          <label className="ship-check">
            <input type="checkbox" checked={all} disabled={!git.trusted} onChange={(e) => setAll(e.target.checked)} />
            Stage all
          </label>
          <span className="faint">
            {all ? `${git.changed} changed` : `${git.staged.length} staged`}
            {all && git.untracked_count > 0 ? `, ${git.untracked_count} new` : ""}
          </span>
          <span className="spacer" />
          <button type="submit" className="button small-btn primary" disabled={!canCommit}>
            Commit
          </button>
          <button
            type="button"
            className="button small-btn"
            disabled={!canPush}
            onClick={() =>
              void run({ op: "workspace_push", ws }, () => {
                setRejected(false);
                setNote(`Pushed ${git.branch} to ${git.remote}.`);
                void loadPr();
              })
            }
          >
            Push
          </button>
        </div>
      </form>
      {all && git.trusted && git.untracked_count > 0 && (
        <p className="ship-new faint" title={git.untracked.join("\n")}>
          New files included: <span className="mono">{git.untracked.slice(0, 5).join(", ")}</span>
          {git.untracked_count > 5 ? ` and ${git.untracked_count - 5} more` : ""}
        </p>
      )}
      {error && (
        <div className="dp-err" role="alert">
          {error}
          {output && <pre className="ship-out">{output}</pre>}
          {error.includes("replace it with a lease") && !rejected && (
            <button type="button" className="button small-btn quiet" onClick={() => setRejected(true)}>
              Replace the remote branch…
            </button>
          )}
        </div>
      )}
      {rejected && git.upstream_sha && (
        <div className="ship-lease">
          <span>
            Replace {git.remote}/{git.branch} only while it is still at{" "}
            <span className="mono">{git.upstream_sha.slice(0, 7)}</span> (as of the last fetch).{" "}
            {git.behind
              ? `This drops ${git.behind} commit${git.behind === 1 ? "" : "s"} only the remote has:`
              : "No remote-only commits are known; fetch first if others push to it."}
          </span>
          {git.behind_commits.length > 0 && (
            <ul className="ship-drop mono">
              {git.behind_commits.map((c) => (
                <li key={c}>{c}</li>
              ))}
              {(git.behind ?? 0) > git.behind_commits.length && (
                <li>and {(git.behind ?? 0) - git.behind_commits.length} more</li>
              )}
            </ul>
          )}
          {confirmLease ? (
            <button
              type="button"
              className="button small-btn danger"
              disabled={busy || !live}
              onClick={() => {
                setConfirmLease(false);
                void run(
                  { op: "workspace_push", ws, lease: git.upstream_sha ?? "", dropping: git.behind ?? 0 },
                  () => {
                    setRejected(false);
                    setNote(`Replaced ${git.remote}/${git.branch}.`);
                  },
                );
              }}
            >
              Replace for good
            </button>
          ) : (
            <button type="button" className="button small-btn quiet" onClick={() => setConfirmLease(true)}>
              Push with lease
            </button>
          )}
        </div>
      )}
      {note && (
        <p className="dp-note" onClick={() => setNote(null)}>
          {note}
        </p>
      )}
      {git.trusted && git.upstream_sha && pr === null && !prForm && (
        <button
          type="button"
          className="button small-btn"
          disabled={!live || busy}
          onClick={() => setPrForm({ title: git.pr_title, body: git.pr_body, base: git.base ?? "", draft: false })}
        >
          Open a pull request
        </button>
      )}
      {prForm && (
        <form
          className="ship-form"
          aria-label="Pull request"
          onSubmit={(e) => {
            e.preventDefault();
            void run(
              {
                op: "workspace_pr_create",
                ws,
                title: prForm.title,
                body: prForm.body,
                ...(prForm.base ? { base: prForm.base } : {}),
                ...(prForm.draft ? { draft: true } : {}),
              },
              (a) => {
                setPrForm(null);
                setNote(safeUrl(a.url) ? `Opened ${a.url}` : "Pull request opened.");
                void loadPr();
              },
            );
          }}
        >
          <input
            aria-label="PR title"
            maxLength={256}
            value={prForm.title}
            onChange={(e) => setPrForm({ ...prForm, title: e.target.value })}
          />
          <textarea
            rows={4}
            aria-label="PR description"
            maxLength={65536}
            value={prForm.body}
            onChange={(e) => setPrForm({ ...prForm, body: e.target.value })}
          />
          <div className="ship-row">
            <label className="ship-check">
              into
              <input
                aria-label="Base branch"
                className="mono ship-base"
                value={prForm.base}
                onChange={(e) => setPrForm({ ...prForm, base: e.target.value })}
              />
            </label>
            <label className="ship-check">
              <input
                type="checkbox"
                checked={prForm.draft}
                onChange={(e) => setPrForm({ ...prForm, draft: e.target.checked })}
              />
              Draft
            </label>
            <span className="spacer" />
            <button type="button" className="button small-btn quiet" onClick={() => setPrForm(null)}>
              Cancel
            </button>
            <button type="submit" className="button small-btn primary" disabled={busy || !live || !prForm.title.trim()}>
              Create PR
            </button>
          </div>
        </form>
      )}
    </section>
  );
}
