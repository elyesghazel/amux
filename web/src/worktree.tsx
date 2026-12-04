// Worktree workspaces (#40): the new-workspace form that creates a branch and
// worktree, and closing a workspace with keep / remove for its worktree.

import { type FormEvent, useEffect, useRef, useState } from "react";
import { Icon, ProviderMark } from "./icons";
import { modeLabel } from "./modes";
import { Dialog } from "./palette";
import type { CloseRefusal, Presets, WorkspaceMeta, WorktreeSpec } from "./protocol";
import { basename } from "./model";
import { shortPath } from "./sidebar";

/** A quick client-side check; the daemon runs `git check-ref-format`. */
function branchProblem(name: string): string | null {
  if (!name) return null;
  if (name.startsWith("-")) return "can't start with '-'";
  if (/[\s~^:?*[\\\x00-\x1f\x7f]|\.\.|@\{|\/\/|^\/|\/$|\.lock$|\.$/.test(name)) return "not a valid branch name";
  return null;
}

type Preset = Presets["presets"][number];

/** The line under a preset's name: what it starts. */
function presetNote(p: Preset): string {
  if (!p.agent) return p.command.join(" ") || "shell";
  const provider = p.agent === "codex" || p.agent === "acp" ? p.agent : "claude";
  const name = provider === "codex" ? "Codex" : provider === "acp" ? "ACP" : "Claude";
  return `${name}, ${modeLabel(provider, p.permission_mode)}`;
}

function Head({ title, note, onClose }: { title: string; note: string; onClose(): void }) {
  return (
    <header className="dlg-head">
      <h2>{title}</h2>
      <span className="faint">{note}</span>
      <button type="button" className="icon-btn" aria-label="Close" onClick={onClose}>
        <Icon name="x" />
      </button>
    </header>
  );
}

interface NewProps {
  /** The repository the focused pane is in. */
  repo: string;
  presets: Presets["presets"];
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

  async function submit(event?: FormEvent) {
    event?.preventDefault();
    const name = branch.trim();
    if (!name || problem || busy) return;
    setBusy(true);
    const err = await onCreate(preset, { branch: name, ...(base.trim() ? { base: base.trim() } : {}) });
    setBusy(false);
    if (err) setError(err);
    else onClose();
  }

  return (
    <Dialog label="New worktree workspace" onClose={onClose} className="dlg">
      <form
        onSubmit={submit}
        onKeyDown={(e) => {
          if (e.key === "Escape") onClose();
          if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) void submit(e);
        }}
      >
        <Head title="New worktree workspace" note={`in ${basename(repo)}`} onClose={onClose} />
        <div className="dlg-body">
          <fieldset className="dlg-field">
            <legend>Preset</legend>
            <div className="tiles">
              {presets.map((p) => (
                <label key={p.name} className="tile">
                  <input type="radio" name="preset" checked={p.name === preset} onChange={() => setPreset(p.name)} />
                  <b>
                    {p.agent ? <ProviderMark provider={p.agent} /> : <Icon name="term" />}
                    <span>{p.name}</span>
                  </b>
                  <span title={presetNote(p)}>{presetNote(p)}</span>
                </label>
              ))}
            </div>
          </fieldset>
          <div className="dlg-field">
            <span className="dlg-l">Repository</span>
            <p className="dlg-path mono" title={repo}>
              <Icon name="folder" />
              <span>{shortPath(repo)}</span>
            </p>
          </div>
          <div className="dlg-two">
            <label className="dlg-field">
              <span className="dlg-l">Worktree branch</span>
              <span className="dlg-in">
                <Icon name="branch" />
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
              </span>
              <span className="dlg-hint">A new branch with its own checkout. Every pane starts there.</span>
            </label>
            <label className="dlg-field">
              <span className="dlg-l">From</span>
              <span className="dlg-in">
                <Icon name="branch" />
                <input
                  value={base}
                  onChange={(e) => setBase(e.target.value)}
                  placeholder="HEAD"
                  autoComplete="off"
                  spellCheck={false}
                />
              </span>
              <span className="dlg-hint">A branch, tag or commit.</span>
            </label>
          </div>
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
        </div>
        <footer className="dlg-foot">
          <span className="faint dlg-key">Ctrl Enter to create</span>
          <button type="button" className="button quiet" onClick={onClose}>
            Cancel
          </button>
          <button type="submit" className="button primary" disabled={!branch.trim() || !!problem || busy}>
            Create
          </button>
        </footer>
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
  const cancel = useRef<HTMLButtonElement>(null);
  useEffect(() => cancel.current?.focus(), []);
  const wt = ws.worktree;

  async function run(remove: boolean, force: boolean) {
    setBusy(true);
    const refused = await onCloseWorkspace(remove, force);
    setBusy(false);
    if (refused) setRefusal(refused);
    else onClose();
  }

  return (
    <Dialog label="Close workspace" onClose={onClose} className="dlg">
      <div className="dlg-box" onKeyDown={(e) => e.key === "Escape" && onClose()}>
        <Head title={`Close ${label}`} note="" onClose={onClose} />
        <div className="dlg-body">
          {wt ? (
            <>
              <p className="dlg-path mono" title={wt.path}>
                <Icon name="branch" />
                <b>{wt.branch}</b>
                <span className="faint">{shortPath(wt.path)}</span>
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
        </div>
        <footer className="dlg-foot">
          <button ref={cancel} type="button" className="button quiet" onClick={onClose}>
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
          <button type="button" className="button primary" disabled={busy} onClick={() => run(false, false)}>
            {wt ? "Keep worktree" : "Close"}
          </button>
        </footer>
      </div>
    </Dialog>
  );
}
