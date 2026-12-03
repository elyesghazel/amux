// Home: what shows when nothing is open (screens 01-03). One big prompt box
// with the folder and model pickers, then the recent threads. Sending starts
// an agent pane in that folder and opens it.

import { type KeyboardEvent, useEffect, useMemo, useRef, useState } from "react";
import { Icon, Logo, ProviderMark } from "./icons";
import { type ProjectView, activity, basename } from "./model";
import { ModePicker } from "./modes";
import type { PaneId, PaneMeta } from "./protocol";
import { Avatar, shortPath } from "./sidebar";
import { visible } from "./agent";

export interface HomeStart {
  provider: "claude" | "codex";
  /** A mode picked on the home prompt; null keeps the preset's. */
  mode?: string | null;
  cwd: string | null;
  prompt: string;
}

interface Folder {
  path: string;
  branch: string | null;
}

interface HomeProps {
  projects: ProjectView[];
  env: string;
  onStart(start: HomeStart): Promise<string | null>;
  onOpen(ws: number, pane: PaneId): void;
}

const providers = [
  { id: "claude", name: "Claude", note: "default model" },
  { id: "codex", name: "Codex", note: "default model" },
] as const;

/** Folders agents and terminals already run in, most recent workspace first. */
function recentFolders(projects: ProjectView[]): Folder[] {
  const seen = new Map<string, Folder>();
  for (const project of projects) {
    for (const ws of project.workspaces) {
      for (const { pane } of ws.agents) {
        if (pane.cwd && !seen.has(pane.cwd)) seen.set(pane.cwd, { path: pane.cwd, branch: pane.branch });
      }
    }
  }
  return [...seen.values()].slice(0, 8);
}

export function Home({ projects, env, onStart, onOpen }: HomeProps) {
  const folders = useMemo(() => recentFolders(projects), [projects]);
  const [text, setText] = useState("");
  const [folder, setFolder] = useState<Folder | null>(null);
  const [provider, setProvider] = useState<"claude" | "codex">("claude");
  const [mode, setMode] = useState<string | null>(null);
  const [open, setOpen] = useState<"folder" | "model" | null>(null);
  const [typed, setTyped] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const box = useRef<HTMLTextAreaElement>(null);
  const chosen = folder ?? folders[0] ?? null;

  useEffect(() => box.current?.focus(), []);

  async function send() {
    const prompt = text.trim();
    if (!prompt || busy) return;
    setBusy(true);
    setError(null);
    const err = await onStart({ provider, mode, cwd: chosen?.path ?? null, prompt });
    setBusy(false);
    if (err) setError(err);
    else {
      setText("");
      // A picked mode is for one start: the next one asks again.
      setMode(null);
    }
  }

  // Bypass was confirmed for one folder: another folder starts over.
  function pickFolder(next: Folder) {
    if (next.path !== chosen?.path) setMode(null);
    setFolder(next);
  }

  function onKey(e: KeyboardEvent<HTMLTextAreaElement>) {
    if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
      e.preventDefault();
      void send();
    }
    if (e.key === "Escape") setOpen(null);
  }

  const recent: { pane: PaneMeta; ws: number; where: string }[] = [];
  for (const project of projects) {
    for (const ws of project.workspaces) {
      for (const { pane } of ws.agents) {
        if (pane.agent) recent.push({ pane, ws: ws.ws.id, where: `${project.label} / ${ws.label}` });
      }
    }
  }

  return (
    <div className="home">
      <div className="home-in">
        <span className="home-mark">
          <Logo />
        </span>
        <h1 className="home-h">
          What should an agent work on?
          <span>It starts in the folder below. You can close the app, it keeps running on {env}.</span>
        </h1>
        <div className="cmp home-cmp">
          <textarea
            ref={box}
            className="cmp-t"
            value={text}
            rows={4}
            placeholder="Describe the task. Shift+Enter for a new line."
            aria-label="Task for the new agent"
            onChange={(e) => setText(e.target.value)}
            onKeyDown={onKey}
          />
          <div className="cmp-b">
            <button
              type="button"
              className="chip"
              aria-expanded={open === "folder"}
              onClick={() => setOpen(open === "folder" ? null : "folder")}
              title={chosen?.path ?? "The daemon's default folder"}
            >
              <Icon name="folder" />
              <b>{chosen ? basename(chosen.path) : "Pick a folder"}</b>
              {chosen?.branch && (
                <span className="mono faint chip-branch">
                  <Icon name="branch" />
                  {chosen.branch}
                </span>
              )}
              <Icon name="chevDown" className="cv" />
            </button>
            <button
              type="button"
              className="chip"
              aria-expanded={open === "model"}
              onClick={() => setOpen(open === "model" ? null : "model")}
            >
              <ProviderMark provider={provider} />
              {provider === "claude" ? "Claude" : "Codex"}
              <Icon name="chevDown" className="cv" />
            </button>
            <ModePicker
              provider={provider}
              mode={mode ?? "default"}
              variant="chip"
              below
              cwd={chosen?.path ?? null}
              onPick={async (picked) => {
                setMode(picked);
                return null;
              }}
            />
            <span className="spacer" />
            <button
              type="button"
              className="send"
              aria-label="Send"
              title="Send (Enter)"
              disabled={!text.trim() || busy}
              onClick={() => void send()}
            >
              <Icon name="arrowUp" />
            </button>
          </div>
          {open === "folder" && (
            <div className="pop home-pop" role="listbox" aria-label="Folders">
              <form
                className="pop-in"
                onSubmit={(e) => {
                  e.preventDefault();
                  const path = typed.trim();
                  if (!path) return;
                  // The daemon resolves relative paths against its own folder
                  // and does not expand ~, so only full paths are accepted.
                  if (!path.startsWith("/")) {
                    setError(`Use a full path on ${env}, starting with /`);
                    return;
                  }
                  setError(null);
                  pickFolder({ path, branch: null });
                  setTyped("");
                  setOpen(null);
                }}
              >
                <Icon name="search" />
                <input
                  value={typed}
                  onChange={(e) => setTyped(e.target.value)}
                  placeholder={`A folder on ${env}, e.g. /srv/app`}
                  aria-label="Folder path"
                  autoFocus
                />
              </form>
              {folders.length > 0 && <div className="pop-h">Recent</div>}
              {folders.map((f) => (
                <button
                  key={f.path}
                  type="button"
                  role="option"
                  aria-selected={f.path === chosen?.path}
                  className="pop-o"
                  onClick={() => {
                    pickFolder(f);
                    setOpen(null);
                  }}
                >
                  <Icon name="folder" />
                  {basename(f.path)}
                  <span className="r mono faint">{shortPath(f.path)}</span>
                  {f.path === chosen?.path && <Icon name="check" className="ok" />}
                </button>
              ))}
            </div>
          )}
          {open === "model" && (
            <div className="pop home-pop model" role="listbox" aria-label="Provider">
              {providers.map((p) => (
                <button
                  key={p.id}
                  type="button"
                  role="option"
                  aria-selected={p.id === provider}
                  className="pop-o"
                  onClick={() => {
                    setProvider(p.id);
                    if (p.id !== provider) setMode(null);
                    setOpen(null);
                  }}
                >
                  <ProviderMark provider={p.id} />
                  {p.name}
                  <span className="r faint">{p.note}</span>
                  {p.id === provider && <Icon name="check" className="ok" />}
                </button>
              ))}
            </div>
          )}
        </div>
        {error && <p className="home-err">{error}</p>}
        {recent.length > 0 && (
          <section className="home-rec" aria-label="Recent threads">
            <div className="home-rec-h">
              Recent<span className="spacer" />
              <span className="faint">Ctrl K to search all</span>
            </div>
            {recent.slice(0, 6).map(({ pane, ws, where }) => (
              <button
                key={pane.id}
                type="button"
                className={`ag flat ${activity(pane)}`}
                onClick={() => onOpen(ws, pane.id)}
              >
                <Avatar pane={pane} />
                <span className="ag-name">{pane.agent?.provider ?? pane.title}</span>
                <span className="ag-msg">{visible(pane.last_message || pane.title)}</span>
                <span className="home-w mono">{where}</span>
              </button>
            ))}
          </section>
        )}
      </div>
    </div>
  );
}
