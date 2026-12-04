// Home: what shows when nothing is open (screens 01-03). One big prompt box
// with the folder and model pickers, then the recent threads. Sending starts
// an agent pane in that folder and opens it. Continuing a thread (19) opens
// it with the agent's handoff brief as an editable draft: text only, and
// sent only when the person presses Send.

import { type KeyboardEvent, useEffect, useMemo, useRef, useState } from "react";
import { type HomeModeChoice, choiceAfterFolder, homeSendAction, homeStartError, modeForHome } from "./home-send";
import { Icon, Logo, ProviderMark } from "./icons";
import { appended, dictationPrefs } from "./dictation";
import { DictationPanel, InstallOffer, MicButton, useDictation, useDictationKeys } from "./dictate";
import { type ProjectView, activity, basename } from "./model";
import { BYPASS, ModePicker, modeLabel } from "./modes";
import { ModelPicker } from "./model-picker";
import { type ModelChoice, lastChoice, rememberChoice } from "./model-choice";
import type { ContinueDraft } from "./continuation";
import type { PaneId, PaneMeta } from "./protocol";
import { Avatar, shortPath } from "./sidebar";
import { visible } from "./agent";

type HomeProvider = "claude" | "codex" | "acp";

export interface HomeStart {
  provider: HomeProvider;
  /** A mode picked on the home prompt; null keeps the preset's. */
  mode?: string | null;
  cwd: string;
  prompt: string;
  /** A model for the new agent: picked, remembered, or carried over. */
  model?: string | null;
  /** A reasoning effort for it (#77). */
  effort?: string | null;
  /** Continue this pane's thread (#57). */
  continueFrom?: PaneId;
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
  /** Continue a thread from its brief; the parent remounts Home per draft. */
  draft?: ContinueDraft | null;
  onDiscard?(): void;
}

const providers = [
  { id: "claude", name: "Claude", note: "Anthropic" },
  { id: "codex", name: "Codex", note: "OpenAI" },
  // An ACP agent (#78); the vetted install (#79) sets it up on a local model.
  { id: "acp", name: "OpenCode", note: "ACP · local models" },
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

export function Home({ projects, env, onStart, onOpen, draft, onDiscard }: HomeProps) {
  const folders = useMemo(() => recentFolders(projects), [projects]);
  // The brief goes in as the value of a textarea: text, never markup, with
  // invisible characters shown.
  const [text, setText] = useState(() => (draft ? visible(draft.text) : ""));
  const [folder, setFolder] = useState<Folder | null>(() =>
    draft?.cwd ? { path: draft.cwd, branch: draft.branch } : null,
  );
  const [provider, setProvider] = useState<HomeProvider>(draft?.provider ?? "claude");
  // Auto and Bypass are not in a draft's mode: the person picks them again.
  const [modeChoice, setModeChoice] = useState<HomeModeChoice | null>(() =>
    draft?.mode ? { mode: draft.mode, provider: draft.provider, cwd: draft.cwd } : null,
  );
  const cwd = folder?.path ?? null;
  const mode = modeForHome(modeChoice, provider, cwd);
  // The last model and effort per provider (#77); a continued thread keeps
  // its own model.
  const [choices, setChoices] = useState<Record<string, ModelChoice>>(() => ({
    claude: lastChoice("claude"),
    codex: lastChoice("codex"),
    acp: lastChoice("acp"),
  }));
  const choice: ModelChoice =
    draft && provider === draft.provider && draft.model
      ? { model: draft.model, effort: choices[provider].effort }
      : choices[provider];
  const model = choice.model;
  const [open, setOpen] = useState<"folder" | "model" | null>(null);
  const [typed, setTyped] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // Bypass was picked before a folder: the folder list says why it opened.
  const [bypassWaits, setBypassWaits] = useState(false);
  const box = useRef<HTMLTextAreaElement>(null);

  // A brief can open by itself when it is ready: it takes no focus then, so
  // keys meant for something else don't land in it. On a touch screen the
  // box waits for a tap: focus there means the keyboard (102).
  useEffect(() => {
    if (!draft && !matchMedia("(pointer: coarse)").matches) box.current?.focus();
  }, [draft]);

  // Dictated text (#63). A brief is only ever sent by pressing Send.
  const [dictated, setDictated] = useState(false);
  const autoSend = useRef(false);
  const dictation = useDictation(true, (spoken) => {
    setText((now) => appended(now, spoken));
    setDictated(true);
    // Nor does a spoken sentence start an agent that acts without asking.
    autoSend.current = dictationPrefs.get().send && !draft && mode !== "auto" && mode !== BYPASS;
  });
  const dictationKey = useDictationKeys(dictation);
  const sendAction = homeSendAction(text, cwd, busy || dictation.active);
  useEffect(() => {
    if (!dictated || !autoSend.current) return;
    autoSend.current = false;
    void send();
  });
  const wasDictating = useRef(false);
  useEffect(() => {
    if (wasDictating.current && !dictation.active && matchMedia("(pointer: fine)").matches) box.current?.focus();
    wasDictating.current = dictation.active;
  }, [dictation.active]);

  async function send() {
    if (sendAction.kind === "disabled") return;
    if (sendAction.kind === "pick-folder") {
      setError(null);
      setOpen("folder");
      return;
    }
    setBusy(true);
    setError(null);
    const err = await onStart({
      provider,
      mode,
      cwd: sendAction.cwd,
      prompt: sendAction.prompt,
      // ACP agents take their model from their own config (#79).
      model: provider === "acp" ? null : model,
      effort: provider === "acp" ? null : choice.effort,
      continueFrom: draft?.from,
    });
    setBusy(false);
    if (err) setError(homeStartError(err));
    else {
      setText("");
      setDictated(false);
      // A picked mode is for one start: the next one asks again.
      setModeChoice(null);
    }
  }

  function pickFolder(next: Folder) {
    setError(null);
    setBypassWaits(false);
    setModeChoice((now) => choiceAfterFolder(now, folder?.path ?? null, next.path));
    setFolder(next);
  }

  function onKey(e: KeyboardEvent<HTMLTextAreaElement>) {
    if (dictationKey(e)) return;
    // In a brief Enter is a new line; only Ctrl/Cmd+Enter or the button sends.
    const sends = draft ? e.ctrlKey || e.metaKey : !e.shiftKey;
    if (e.key === "Enter" && sends && !e.nativeEvent.isComposing) {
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
        {draft ? (
          <h1 className="home-h">
            Continue in a new thread
            <span>
              Brief from {visible(draft.title)}
              {draft.cwd ? ` in ${basename(draft.cwd)}` : ""}, written by the agent: check it, edit anything, then
              Send. The old thread stays as it is until then.
            </span>
          </h1>
        ) : (
          <h1 className="home-h">
            What should an agent work on?
            <span>It starts in the folder below. You can close the app, it keeps running on {env}.</span>
          </h1>
        )}
        <div className="cmp home-cmp">
          {dictation.active && <DictationPanel dictation={dictation} />}
          <textarea
            hidden={dictation.active}
            ref={box}
            className="cmp-t"
            value={text}
            rows={draft ? 14 : 4}
            placeholder="Describe the task. Shift+Enter for a new line."
            aria-label={draft ? "Handoff brief for the new thread" : "Task for the new agent"}
            onChange={(e) => setText(e.target.value)}
            onKeyDown={onKey}
          />
          {dictated && text !== "" && !dictation.active && (
            <p className="dict-note faint">
              <Icon name="mic" />
              dictated, edit before sending
            </p>
          )}
          <div className="cmp-b">
            <button
              type="button"
              className="chip"
              aria-expanded={open === "folder"}
              onClick={() => setOpen(open === "folder" ? null : "folder")}
              title={folder?.path ?? "Pick a folder for the agent"}
            >
              <Icon name="folder" />
              <b>{folder ? basename(folder.path) : "Pick a folder"}</b>
              {folder?.branch && (
                <span className="mono faint chip-branch">
                  <Icon name="branch" />
                  {folder.branch}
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
              {providers.find((p) => p.id === provider)?.name}
              <Icon name="chevDown" className="cv" />
            </button>
            <ModelPicker
              provider={provider}
              choice={choice}
              below
              onPick={async (picked) => {
                setChoices((now) => ({ ...now, [provider]: picked }));
                rememberChoice(provider, picked);
                return null;
              }}
            />
            <ModePicker
              key={`${provider}:${cwd ?? ""}`}
              provider={provider}
              mode={mode ?? "default"}
              variant="chip"
              below
              cwd={cwd}
              onBypassNeedsFolder={() => {
                setBypassWaits(true);
                setOpen("folder");
              }}
              onPick={async (picked) => {
                setModeChoice({ mode: picked, provider, cwd });
                return null;
              }}
            />
            <span className="spacer" />
            <MicButton dictation={dictation} />
            <button
              type="button"
              className="send"
              aria-label="Send"
              title={!folder ? "Pick a folder before sending" : draft ? "Send (Ctrl+Enter)" : "Send (Enter)"}
              disabled={sendAction.kind === "disabled"}
              onClick={() => void send()}
            >
              <Icon name="arrowUp" />
            </button>
          </div>
          {open === "folder" && (
            <div className="pop home-pop" role="listbox" aria-label="Folders">
              {bypassWaits && (
                <p className="pop-f faint" role="status">
                  Bypass holds for one folder: pick it here, then choose Bypass again.
                </p>
              )}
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
                  onKeyDown={(e) => {
                    if (e.key === "Escape") {
                      setOpen(null);
                      box.current?.focus();
                    }
                  }}
                  autoFocus
                />
              </form>
              {folders.length > 0 && <div className="pop-h">Recent</div>}
              {folders.map((f) => (
                <button
                  key={f.path}
                  type="button"
                  role="option"
                  aria-selected={f.path === folder?.path}
                  className="pop-o"
                  onClick={() => {
                    pickFolder(f);
                    setOpen(null);
                  }}
                >
                  <Icon name="folder" />
                  {basename(f.path)}
                  <span className="r mono faint">{shortPath(f.path)}</span>
                  {f.path === folder?.path && <Icon name="check" className="ok" />}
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
                    if (p.id !== provider) setModeChoice(null);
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
        {draft && (
          <div className="home-cont">
            <span>
              From {visible(draft.title)}. Ctrl+Enter or the arrow sends. Folder, model and mode carried over
              {draft.branch ? `; it works on ${draft.branch} in the same folder` : ""}.
            </span>
            {draft.was && (
              <span className="home-was">
                It ran in {modeLabel(draft.provider, draft.was)}: this one starts in {modeLabel(draft.provider, draft.mode)}.
                Pick {modeLabel(draft.provider, draft.was)} again to use it.
              </span>
            )}
            <span className="spacer" />
            <button type="button" className="button quiet" onClick={onDiscard}>
              Discard
            </button>
          </div>
        )}
        {(error ?? dictation.error) && (
          <p className="home-err" role="status">
            {error ?? visible(dictation.error!)}
            {!error && <InstallOffer dictation={dictation} />}
          </p>
        )}
        {!draft && recent.length > 0 && (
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
