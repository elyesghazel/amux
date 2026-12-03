// Worktree workspaces (#40): the new-workspace form that creates a branch and
// worktree, and closing a workspace with keep / remove for its worktree.

import { type FormEvent, useEffect, useRef, useState } from "react";
import { Icon } from "./icons";
import { Dialog } from "./palette";
import type { CloseRefusal, WorkspaceMeta, WorktreeSpec } from "./protocol";
import { shortPath } from "./sidebar";

/** A quick client-side check; the daemon runs `git check-ref-format`. */
function branchProblem(name: string): string | null {
  if (!name) return null;
  if (name.startsWith("-")) return "can't start with '-'";
  if (/[\s~^:?*[\\\x00-\x1f\x7f]|\.\.|@\{|\/\/|^\/|\/$|\.lock$|\.$/.test(name)) return "not a valid branch name";
  return null;
}

interface NewProps {
  /** The repository the focused pane is in. */
  repo: string;
  presets: string[];
  defaultPreset: string;
  /** Whether the repository is trusted in perch; null while unknown. */
  trusted: boolean | null;
  onCreate(preset: string, spec: WorktreeSpec): Promise<string | null>;
  onClose(): void;
}

export function NewWorktree({ repo, presets, defaultPreset, trusted, onCreate, onClose }: NewProps) {
  const [branch, setBranch] = useState("");
  const [base, setBase] = useState("");
  const [preset, setPreset] = useState(defaultPreset);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const first = useRef<HTMLInputElement>(null);
  useEffect(() => first.current?.focus(), []);
  const problem = branchProblem(branch.trim());

  async function submit(event: FormEvent) {
    event.preventDefault();
    const name = branch.trim();
    if (!name || problem || busy) return;
    setBusy(true);
    const err = await onCreate(preset, { branch: name, ...(base.trim() ? { base: base.trim() } : {}) });
    setBusy(false);
    if (err) setError(err);
    else onClose();
  }

  return (
    <Dialog label="New worktree workspace" onClose={onClose} className="settings wt-dialog">
      <form onSubmit={submit} onKeyDown={(e) => e.key === "Escape" && onClose()}>
        <h2>New worktree workspace</h2>
        <p className="muted small wt-repo" title={repo}>
          <Icon name="folder" />
          <span className="mono">{shortPath(repo)}</span>
        </p>
        <label className="field">
          <span>Branch</span>
          <input
            ref={first}
            value={branch}
            onChange={(e) => {
              setBranch(e.target.value);
              setError(null);
            }}
            placeholder="feat/login-form"
            autoComplete="off"
            spellCheck={false}
            aria-invalid={problem ? "true" : undefined}
          />
        </label>
        <label className="field">
          <span>From</span>
          <input
            value={base}
            onChange={(e) => setBase(e.target.value)}
            placeholder="HEAD"
            autoComplete="off"
            spellCheck={false}
          />
        </label>
        <label className="field">
          <span>Start</span>
          <select value={preset} onChange={(e) => setPreset(e.target.value)}>
            {presets.map((p) => (
              <option key={p} value={p}>
                {p}
              </option>
            ))}
          </select>
        </label>
        <p className="muted small">
          A new branch with its own checkout. Every pane of the workspace starts there.
        </p>
        {trusted !== null && (
          <p className={`small wt-trust ${trusted ? "trusted" : "untrusted"}`}>
            <Icon name={trusted ? "check" : "lock"} />
            <span>
              {trusted
                ? base.trim() && base.trim() !== "HEAD"
                  ? "Repository trusted. The worktree is trusted too only if From is a local branch."
                  : "Repository trusted. The worktree is trusted too: agents load its project settings."
                : "Repository not trusted in perch. Its hooks and filters don't run, and the worktree isn't trusted either."}
            </span>
          </p>
        )}
        {(problem || error) && <p className="wt-error small">{problem ?? error}</p>}
        <div className="dialog-actions">
          <button type="button" className="button quiet" onClick={onClose}>
            Cancel
          </button>
          <button type="submit" className="button primary" disabled={!branch.trim() || !!problem || busy}>
            Create
          </button>
        </div>
      </form>
    </Dialog>
  );
}

interface CloseProps {
  ws: WorkspaceMeta;
  label: string;
  onCloseWorkspace(remove: boolean, force: boolean): Promise<CloseRefusal | null>;
  onClose(): void;
}

/** Close a workspace. One with a worktree offers keep (default) or remove;
 * remove is refused while work would be lost, and then offers force. */
export function CloseWorkspace({ ws, label, onCloseWorkspace, onClose }: CloseProps) {
  const [refusal, setRefusal] = useState<CloseRefusal | null>(null);
  const [busy, setBusy] = useState(false);
  const keep = useRef<HTMLButtonElement>(null);
  useEffect(() => keep.current?.focus(), []);
  const wt = ws.worktree;

  async function run(remove: boolean, force: boolean) {
    setBusy(true);
    const refused = await onCloseWorkspace(remove, force);
    setBusy(false);
    if (refused) setRefusal(refused);
    else onClose();
  }

  return (
    <Dialog label="Close workspace" onClose={onClose} className="settings wt-dialog">
      <div onKeyDown={(e) => e.key === "Escape" && onClose()}>
        <h2>Close {label}</h2>
        {wt ? (
          <>
            <p className="wt-repo small">
              <Icon name="branch" />
              <span className="mono">{wt.branch}</span>
              <span className="mono faint" title={wt.path}>
                {shortPath(wt.path)}
              </span>
            </p>
            <p className="muted small">
              Closes every pane. Keep the worktree to come back to it, or remove it. The branch stays
              either way.
            </p>
          </>
        ) : (
          <p className="muted small">Closes every pane of this workspace.</p>
        )}
        {refusal && <p className="wt-error small">{refusal.error}</p>}
        <div className="dialog-actions">
          <button type="button" className="button quiet" onClick={onClose}>
            Cancel
          </button>
          {wt && refusal?.workLoss && (
            <button type="button" className="button danger" disabled={busy} onClick={() => run(true, true)}>
              Remove anyway
            </button>
          )}
          {wt && !refusal && (
            <button type="button" className="button" disabled={busy} onClick={() => run(true, false)}>
              Remove worktree
            </button>
          )}
          <button ref={keep} type="button" className="button primary" disabled={busy} onClick={() => run(false, false)}>
            {wt ? "Keep worktree" : "Close"}
          </button>
        </div>
      </div>
    </Dialog>
  );
}
