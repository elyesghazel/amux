// Structured agent panes: the agent's events as a chat with tool-call cards.
// Everything an agent sends is untrusted. It is only ever rendered as React
// text (never as HTML), and JSON inputs are shown with JSON.stringify.

import { appended, dictationPrefs } from "./dictation";
import { DictationPanel, InstallOffer, MicButton, useDictation, useDictationKeys } from "./dictate";
import {
  type ClipboardEvent,
  type DragEvent,
  type FormEvent,
  type KeyboardEvent,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { AttachmentList, FileLinks, useAttachments, withAttachments } from "./attachments";
import { FilePreview, type PreviewSelection } from "./file-preview";
import { carriesFiles, inFolder } from "./files";
import { Icon } from "./icons";
import { Markdown } from "./md";
import { type WidgetAnswer, WidgetContext } from "./widget-view";
import { MemoryCard } from "./memory";
import { mentionAsks, takeMention, withMention } from "./mention-ask";
import { mentionedHandles, type Profile, profileOf } from "./mentions";
import { ComposerMenu, useComposerMenu } from "./composer-menu";
import type { SlashCommand } from "./completions";
import { RoomAsk, type RoomHost, RoomReply, RoomStatus } from "./rooms";
import { BYPASS, ModePicker, modeLabel, nextSafeMode } from "./modes";
import { ModelPicker } from "./model-picker";
import { type ModelChoice, choiceLabel, rememberChoice } from "./model-choice";
import type { AgentDecision, AgentEvent, AgentLimit, MemoryAction, PaneId, PaneMeta, PendingPermission, QueueAction, ReplyResult, ThreadAction } from "./protocol";
import { QueueCards } from "./queue-cards";
import { composerQueues } from "./queue";
import { PlanPanel } from "./plan-panel";
import { compactedHow, compactionSizes, contextPercent, useNow } from "./meters";
import { offersContinue, pastContinueAt } from "./continuation";
import { canPutAside } from "./threads";
import type { PanePorts } from "./ports";
import { visible } from "./visible";

const KEEP_EVENTS = 2000;
/** How many events a window opened at an older event (a search result) loads
 * before it stops following the agent. */
const ANCHOR_KEEP = 500;
/** Events shown before the one a search result jumps to. */
const ANCHOR_BEFORE = 20;
/** A refused subscription is made again after this long: the daemon allows
 * 16 history replays per connection in 10 s. */
const RETRY_MS = 10_500;

interface Log {
  agent: string;
  events: AgentEvent[];
  /** Set while the log shows older history from this event on, not the latest. */
  anchor?: number;
  /** The anchored window is full: no longer subscribed. */
  paused?: boolean;
  /** An event to scroll to once it is loaded. */
  target?: number;
  /** While anchored: the log as it was before the jump, to go back to. */
  previous?: Log;
}

/** Every agent pane's events this page has seen, with the cursor to resume
 * from after a reconnect: (agent id, last event id). */
export class AgentLogs {
  private logs = new Map<PaneId, Log>();
  private gens = new Map<PaneId, number>();
  private errors = new Map<PaneId, string>();
  private retries = new Set<PaneId>();
  private listeners = new Set<() => void>();

  apply(pane: PaneId, agent: string, reset: boolean, events: AgentEvent[]) {
    const old = this.logs.get(pane);
    if (old?.paused) return;
    const base = reset || !old || old.agent !== agent ? [] : old.events;
    const last = base.length ? base[base.length - 1].id : old?.anchor !== undefined ? old.anchor - 1 : 0;
    const fresh = events.filter((e) => typeof e.id === "number" && e.id > last);
    const merged = base.concat(fresh);
    if (old?.anchor !== undefined && old.agent === agent) {
      const paused = merged.length >= ANCHOR_KEEP;
      this.logs.set(pane, { ...old, events: merged.slice(0, ANCHOR_KEEP), paused });
    } else {
      this.logs.set(pane, { agent, events: merged.slice(-KEEP_EVENTS), target: old?.target });
    }
    this.notify();
  }

  get(pane: PaneId): Log | undefined {
    return this.logs.get(pane);
  }

  /** Bumped when the pane has to subscribe again from a new cursor. */
  gen(pane: PaneId): number {
    return this.gens.get(pane) ?? 0;
  }

  cursor(pane: PaneId): { agent?: string; after?: number } {
    const log = this.logs.get(pane);
    if (!log) return {};
    const last = log.events[log.events.length - 1];
    return { agent: log.agent, after: last ? last.id : log.anchor !== undefined ? log.anchor - 1 : 0 };
  }

  /** Show `event` of `agent` in `pane`: scroll to it when the log holds it,
   * else load the history from a little before it. */
  jump(pane: PaneId, agent: string, event: number) {
    const log = this.logs.get(pane);
    const first = log?.events[0];
    const last = log?.events[log.events.length - 1];
    // A full older window no longer loads: past its end is a new jump.
    const loaded = first && last && first.id <= event && (!log.paused || event <= last.id);
    if (log && log.agent === agent && loaded) {
      this.logs.set(pane, { ...log, target: event });
    } else {
      const previous = log && log.anchor === undefined ? { ...log, target: undefined } : log?.previous;
      this.logs.set(pane, {
        agent,
        events: [],
        anchor: Math.max(1, event - ANCHOR_BEFORE),
        target: event,
        previous,
      });
      this.gens.set(pane, this.gen(pane) + 1);
    }
    this.errors.delete(pane);
    this.notify();
  }

  /** The target was shown (or can't be). */
  reached(pane: PaneId) {
    const log = this.logs.get(pane);
    if (log?.target === undefined) return;
    this.logs.set(pane, { ...log, target: undefined });
    this.notify();
  }

  /** The daemon refused to subscribe `pane` (too many history replays in
   * a short time). A jump to older history goes back to what the pane
   * showed before, subscribed again from there (usually no replay); without
   * that, or when that is refused too, it subscribes again once the daemon's
   * window has passed. The pane says why meanwhile. */
  refused(pane: PaneId, message: string) {
    const log = this.logs.get(pane);
    if (log?.anchor !== undefined) {
      if (log.previous) this.logs.set(pane, log.previous);
      else this.logs.delete(pane);
      this.errors.set(pane, `Older history not opened: ${message}`);
      this.gens.set(pane, this.gen(pane) + 1);
    } else {
      if (!this.errors.has(pane)) this.errors.set(pane, `History not loaded: ${message}`);
      if (!this.retries.has(pane)) {
        this.retries.add(pane);
        setTimeout(() => {
          this.retries.delete(pane);
          this.gens.set(pane, this.gen(pane) + 1);
          this.notify();
        }, RETRY_MS);
      }
    }
    this.notify();
  }

  /** Why the pane isn't showing what was asked, until dismissed. */
  error(pane: PaneId): string | undefined {
    return this.errors.get(pane);
  }

  dismiss(pane: PaneId) {
    if (this.errors.delete(pane)) this.notify();
  }

  /** Leave older history and follow the agent again from the latest events. */
  release(pane: PaneId) {
    if (this.logs.get(pane)?.anchor === undefined) return;
    this.logs.delete(pane);
    this.gens.set(pane, this.gen(pane) + 1);
    this.notify();
  }

  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  private notify() {
    this.listeners.forEach((l) => l());
  }
}

export interface AgentHost {
  logs: AgentLogs;
  live: boolean;
  /** The daemon takes uploads and serves downloads (`/files/<pane>`). */
  files: boolean;
  subscribe(pane: PaneId): void;
  unsubscribe(pane: PaneId): void;
  prompt(pane: PaneId, text: string): Promise<ReplyResult>;
  interrupt(pane: PaneId): Promise<ReplyResult>;
  /** Change the prompts waiting for the running turn (#80). */
  queue(pane: PaneId, action: QueueAction): Promise<ReplyResult>;
  memory(action: MemoryAction): Promise<ReplyResult>;
  /** Trust the folder the agent runs in, so its project settings load. */
  trust(pane: PaneId): Promise<ReplyResult>;
  /** Continue the thread on another provider, or switch back to one it ran on. */
  handoff(pane: PaneId, provider: string): Promise<ReplyResult>;
  /** Resume a session parked at a usage limit now. */
  resume(pane: PaneId): Promise<ReplyResult>;
  /** Switch the permission mode (#62); resolves to an error to show, or null. */
  setMode(pane: PaneId, mode: string, confirmBypass: boolean): Promise<string | null>;
  /** Switch model and effort from the next turn on (#77). */
  setModel(pane: PaneId, choice: ModelChoice): Promise<string | null>;
  /** Ask for a handoff brief (#57): written after the running turn, never
   * interrupting it. */
  brief(pane: PaneId): Promise<ReplyResult>;
  /** Open the home view with the pane's ready brief; nothing is sent. */
  continueIn(pane: PaneId): void;
  /** The pane agent `id` runs in, while it is open. */
  paneOf(agent: string): PaneId | null;
  openPane(pane: PaneId): void;
  /** Settle, archive, restore or pin a thread (#32); undefined with a daemon
   * that can't. Failures are shown by the host. */
  thread?: (meta: PaneMeta, action: ThreadAction) => void;
  fork?: (pane: PaneId, agent: string, event: number, replacement?: string) => Promise<ReplyResult>;
  /** Turn a No folder chat into a workspace (#111); undefined unless the
   * pane's folder is a chat and the daemon can move it. */
  chatMove?: (meta: PaneMeta) => void;
  chatsDir?: string | null;
  /** Mentioning profiles (#36); undefined with a daemon that can't. */
  room?: RoomHost;
  /** The ports processes in a pane listen on (#47), or null when the
   * daemon didn't list them. */
  ports?: (pane: PaneId) => Promise<PanePorts | null>;
  /** The agent's slash commands (#82), or null when not listed; undefined
   * with a daemon that can't. */
  commands?: (pane: PaneId) => Promise<SlashCommand[] | null>;
  /** Files in the agent's folder that fit a query (#82). */
  findFiles?: (pane: PaneId, query: string) => Promise<string[] | null>;
  /** The machine the daemon runs on, as shown to people. */
  machine?: string;
}

/** A provider's name for people. */
export function providerName(provider: string): string {
  return provider === "claude" ? "Claude" : provider === "codex" ? "Codex" : provider === "acp" ? "ACP" : provider;
}

/** When a usage limit resets, as local time. */
export function resetsAt(seconds: unknown): string {
  if (typeof seconds !== "number") return "";
  return new Date(seconds * 1000).toLocaleString([], {
    weekday: "short",
    hour: "2-digit",
    minute: "2-digit",
  });
}

function useLog(logs: AgentLogs, pane: PaneId): Log | undefined {
  return useSyncExternalStore(logs.subscribe, () => logs.get(pane));
}

const str = (v: unknown): string => (typeof v === "string" ? v : "");

export { visible };

type Change = { path: string; kind: string; diff: string; movedTo: string };

/** The changes of a Codex file change (`apply_patch`), or null for anything else. */
function codexChanges(tool: string, input: unknown): Change[] | null {
  if (tool !== "apply_patch" || !input || typeof input !== "object") return null;
  const changes = (input as Record<string, unknown>).changes;
  if (!Array.isArray(changes)) return null;
  return changes.map((c) => {
    const o = (c && typeof c === "object" ? c : {}) as Record<string, unknown>;
    const k = (o.kind && typeof o.kind === "object" ? o.kind : {}) as Record<string, unknown>;
    const kind = (str(k.type) || str(o.kind)) + (str(k.move_path) ? ` (move to ${str(k.move_path)})` : "");
    return { path: str(o.path), kind, diff: str(o.diff), movedTo: str(k.move_path) };
  });
}

/** The files a Codex file change touches, or null for other inputs. */
function changedPaths(tool: string, input: unknown): string[] | null {
  return codexChanges(tool, input)?.map((c) => c.path).filter(Boolean) ?? null;
}

/** Whether a tool call created its files: those are shown as output cards,
 * files it only read or edited as small links. */
function createsFiles(tool: string, input: unknown): boolean {
  const changes = codexChanges(tool, input);
  if (changes) return changes.length > 0 && changes.every((c) => c.kind.startsWith("add"));
  return tool === "Write";
}

/** The files a tool call read, wrote or changed that are still there to
 * download, relative to the agent's folder. */
function touchedFiles(tool: string, input: unknown, folder: string | null): string[] {
  const changes = codexChanges(tool, input);
  const o = (input && typeof input === "object" ? input : {}) as Record<string, unknown>;
  const paths = changes
    ? changes.filter((c) => !c.kind.startsWith("delete")).map((c) => c.movedTo || c.path)
    : [str(o.file_path) || str(o.notebook_path)];
  return [...new Set(paths.flatMap((p) => (p ? (inFolder(p, folder) ?? []) : [])))];
}

const SUMMARY_KEYS = ["command", "file_path", "path", "pattern", "url", "description"];

/** The field a summary shows, when the input has one. */
function mainKey(input: unknown): string | null {
  if (input && typeof input === "object") {
    const o = input as Record<string, unknown>;
    for (const key of SUMMARY_KEYS) {
      if (typeof o[key] === "string") return key;
    }
  }
  return null;
}

function mainText(input: unknown): string | null {
  const key = mainKey(input);
  return key === null ? null : ((input as Record<string, unknown>)[key] as string);
}

/** Whether `inputSummary` shows all of the input (the daemon's
 * `summary_whole`): besides the summarized field only a `description`, and a
 * Codex command's `cwd`, may be left out. */
function summaryShowsAll(tool: string, input: unknown): boolean {
  if (codexChanges(tool, input) !== null) return false;
  const key = mainKey(input);
  if (key === null) return (JSON.stringify(input) ?? "").length <= 200;
  const o = input as Record<string, unknown>;
  const text = o[key] as string;
  return (
    text.length <= 200 &&
    !/[\r\n]/.test(text) &&
    Object.entries(o).every(([k, v]) => k === key || v === null || k === "description" || (tool === "shell" && k === "cwd"))
  );
}

/** A one-line summary of a tool input, like the terminal view's. Lines it
 * leaves out are counted, never hidden. */
export function inputSummary(input: unknown, tool = ""): string {
  const changes = changedPaths(tool, input);
  if (changes !== null) {
    const first = changes[0] ?? "(no files)";
    const more = changes.length - 1;
    return visible(more > 0 ? `edit ${first} (+${more} more file${more === 1 ? "" : "s"})` : `edit ${first}`);
  }
  const main = mainText(input);
  if (main !== null) {
    const lines = main.split(/\r\n|\r|\n/);
    const first = lines[0].length > 200 ? lines[0].slice(0, 200) + "..." : lines[0];
    const more = lines.length - 1;
    return visible(more > 0 ? `${first} (+${more} more line${more === 1 ? "" : "s"})` : first);
  }
  const text = JSON.stringify(input) ?? "";
  return visible(text.length > 200 ? text.slice(0, 200) + "..." : text);
}

export function prettyJson(value: unknown): string {
  try {
    return visible(JSON.stringify(value, null, 2) ?? "");
  } catch {
    return visible(String(value));
  }
}

type Item =
  | { type: "user"; id: number; text: string; editable?: boolean }
  | { type: "text"; id: number; text: string; inherited: boolean }
  | { type: "reasoning"; id: number; text: string }
  | { type: "tool"; id: number; name: string; input: unknown; result?: { id?: number; text: string; error: boolean }; useId: string | null }
  | { type: "permission"; id: number; event: AgentEvent; decision?: string }
  | { type: "turn"; id: number; event: AgentEvent; files: number }
  | { type: "notice"; id: number; text: string; level: string }
  | { type: "session"; id: number; session: string; model: string }
  | { type: "limit"; id: number; event: AgentEvent }
  | { type: "handoff"; id: number; event: AgentEvent }
  | { type: "mode"; id: number; event: AgentEvent }
  | { type: "model"; id: number; event: AgentEvent }
  | { type: "compaction"; id: number; event: AgentEvent }
  | { type: "brief"; id: number; event: AgentEvent }
  | { type: "link"; id: number; event: AgentEvent }
  | { type: "ask"; id: number; text: string; to: Profile[] }
  | { type: "reply"; id: number; from: Profile; agent: string; text: string; failed: boolean };

/** How many files the edit tools changed since the previous turn ended. */
function editedFiles(items: Item[]): number {
  const paths = new Set<string>();
  for (let i = items.length - 1; i >= 0; i--) {
    const item = items[i]!;
    if (item.type === "turn") break;
    if (item.type !== "tool" || !item.result || item.result.error) continue;
    const changed = changedPaths(item.name, item.input);
    if (changed) {
      for (const path of changed) paths.add(path);
      continue;
    }
    if (!["Edit", "MultiEdit", "Write", "NotebookEdit"].includes(item.name)) continue;
    const input = item.input as { file_path?: unknown; notebook_path?: unknown } | null;
    const path = input?.file_path ?? input?.notebook_path;
    if (typeof path === "string") paths.add(path);
  }
  return paths.size;
}

function took(ms: number): string {
  if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`;
  const s = Math.round(ms / 1000);
  return `${Math.floor(s / 60)}m ${s % 60}s`;
}

/** Pair tool calls with their results and permission requests with answers. */
function toItems(events: AgentEvent[]): Item[] {
  const items: Item[] = [];
  const tools = new Map<string, Extract<Item, { type: "tool" }>>();
  const asks = new Map<string, Extract<Item, { type: "permission" }>>();
  let userTurn: Extract<Item, { type: "user" }> | undefined;
  // An edit needs the turn before it to be a fork point too, or none at all.
  let anchored = true;
  for (const e of events) {
    switch (e.kind) {
      case "user": {
        const user = { type: "user" as const, id: e.id, text: str(e.text) };
        if (e.steer !== true) userTurn = user;
        items.push(user);
        break;
      }
      case "text":
        items.push({ type: "text", id: e.id, text: str(e.text), inherited: e.fork_history === true });
        break;
      case "room_user": {
        if (e.steer !== true) userTurn = undefined;
        const to = Array.isArray(e.to) ? e.to.flatMap((p) => profileOf(p) ?? []) : [];
        items.push({ type: "ask", id: e.id, text: str(e.text), to });
        break;
      }
      case "room_reply": {
        const from = profileOf(e.from);
        if (from) items.push({ type: "reply", id: e.id, from, agent: str(e.agent), text: str(e.text), failed: e.is_error === true });
        break;
      }
      case "reasoning":
        items.push({ type: "reasoning", id: e.id, text: str(e.text) });
        break;
      case "tool_use": {
        const item = { type: "tool" as const, id: e.id, name: str(e.name), input: e.input, useId: str(e.tool_use_id) || null };
        if (item.useId) tools.set(item.useId, item);
        items.push(item);
        break;
      }
      case "tool_result": {
        const tool = tools.get(str(e.tool_use_id));
        const result = { id: e.id, text: str(e.text), error: e.is_error === true };
        if (tool) tool.result = result;
        else items.push({ type: "notice", id: e.id, text: result.text, level: result.error ? "error" : "info" });
        break;
      }
      case "permission": {
        const item = { type: "permission" as const, id: e.id, event: e };
        asks.set(str(e.request_id), item);
        items.push(item);
        break;
      }
      case "decision": {
        const ask = asks.get(str(e.request_id));
        if (ask) ask.decision = str(e.behavior);
        // A lost request's tool never runs and never gets a result.
        const tool = ask && tools.get(str(ask.event.tool_use_id));
        if (tool && !tool.result && e.behavior === "lost") {
          tool.result = { text: "Not run: the agent stopped while waiting for approval.", error: true };
        }
        break;
      }
      case "turn_end":
        if (userTurn) userTurn.editable = anchored && !!e.codex_turn;
        userTurn = undefined;
        anchored = !!e.codex_turn;
        items.push({ type: "turn", id: e.id, event: e, files: editedFiles(items) });
        break;
      case "notice":
        items.push({ type: "notice", id: e.id, text: str(e.text), level: str(e.level) });
        break;
      case "session":
        items.push({ type: "session", id: e.id, session: str(e.session_id), model: str(e.model) });
        break;
      case "limit":
        items.push({ type: "limit", id: e.id, event: e });
        break;
      case "handoff":
        items.push({ type: "handoff", id: e.id, event: e });
        break;
      case "compaction":
        items.push({ type: "compaction", id: e.id, event: e });
        break;
      case "mode":
        items.push({ type: "mode", id: e.id, event: e });
        break;
      case "model":
        items.push({ type: "model", id: e.id, event: e });
        break;
      case "brief":
        // Waiting and writing show in the bar above the composer.
        if (e.state !== "waiting" && e.state !== "writing") items.push({ type: "brief", id: e.id, event: e });
        break;
      case "continued_to":
      case "continued_from":
        items.push({ type: "link", id: e.id, event: e });
        break;
    }
  }
  return items;
}

/** When the agent started working, re-rendering every second while it works. */
function useWorkingSince(busy: boolean): number | null {
  const [since, setSince] = useState<number | null>(busy ? Date.now() : null);
  const [, tick] = useState(0);
  useEffect(() => {
    if (!busy) {
      setSince(null);
      return;
    }
    setSince((s) => s ?? Date.now());
    const timer = window.setInterval(() => tick((n) => n + 1), 1000);
    return () => window.clearInterval(timer);
  }, [busy]);
  return since;
}

function elapsed(since: number): string {
  const s = Math.max(0, Math.floor((Date.now() - since) / 1000));
  return s < 60 ? `${s}s` : `${Math.floor(s / 60)}m ${String(s % 60).padStart(2, "0")}s`;
}

function failure(result: ReplyResult): string | null {
  return "Err" in result ? result.Err : null;
}

export interface PermissionActions {
  /** Renders the answer buttons for an open request; absent when the client can't answer. */
  render?(pane: PaneMeta, requestId: string): React.ReactNode;
}

export function ChatView({
  meta,
  host,
  permissions,
}: {
  meta: PaneMeta;
  host: AgentHost;
  permissions?: PermissionActions;
}) {
  const pane = meta.id;
  const log = useLog(host.logs, pane);
  const items = useMemo(() => toItems(log?.events ?? []), [log]);
  const list = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const [text, setText] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [sending, setSending] = useState(false);
  const [editing, setEditing] = useState<{ event: number; text: string } | null>(null);
  const [forking, setForking] = useState(false);
  const [forkError, setForkError] = useState<{ event: number; text: string } | null>(null);
  const hostRef = useRef(host);
  hostRef.current = host;
  const agent = meta.agent!;
  const canFork = host.live && !!host.fork && agent.provider === "codex" && !agent.archived;

  async function fork(event: number, replacement?: string) {
    if (!canFork || !host.fork || forking) return;
    setForking(true);
    setForkError(null);
    const failed = failure(await host.fork(pane, agent.id, event, replacement));
    setForking(false);
    if (failed) setForkError({ event, text: failed });
    else setEditing(null);
  }

  function forkControls(item: Item) {
    if (!canFork) return null;
    const failure = forkError?.event === item.id && <div className="error" role="alert">{forkError.text}</div>;
    if (item.type === "user" && item.editable) {
      if (editing?.event !== item.id) {
        return <button type="button" className="button quiet" disabled={forking} onClick={() => {
          setForkError(null);
          setEditing({ event: item.id, text: item.text });
        }}>Edit from here</button>;
      }
      return (
        <form className="fork-edit" onSubmit={(event) => {
          event.preventDefault();
          void fork(item.id, editing.text);
        }}>
          <textarea aria-label="Edited message" autoFocus value={editing.text} rows={3}
            disabled={forking} onChange={(event) => setEditing({ event: item.id, text: event.target.value })} />
          <div className="fork-actions">
            <button type="button" className="button quiet" disabled={forking} onClick={() => {
              setEditing(null);
              setForkError(null);
            }}>Cancel</button>
            <button type="submit" className="button primary" disabled={forking || !editing.text.trim()}>
              Run in new thread
            </button>
          </div>
          {failure}
        </form>
      );
    }
    if (item.type === "turn" && item.event.codex_turn) {
      return <>
        <button type="button" className="button quiet" disabled={forking} onClick={() => void fork(item.id)}>
          Fork from this reply
        </button>
        {failure}
      </>;
    }
    return null;
  }

  const attached = useAttachments(pane);
  // Profiles are mentioned from a thread's own pane, not from a profile's.
  const room = agent.profile ? undefined : host.room;
  const [caret, setCaret] = useState(0);
  const picker = useRef<HTMLInputElement>(null);
  const box = useRef<HTMLTextAreaElement>(null);
  // One line: text and controls share a row. Once the text needs a second
  // line it takes a row of its own above the controls, until it is short again.
  const [tall, setTall] = useState(false);
  const tallAt = useRef(0);
  useLayoutEffect(() => {
    const el = box.current;
    if (!el) return;
    if (text === "" || (!text.includes("\n") && tall && text.length < tallAt.current)) {
      setTall(false);
      return;
    }
    if (tall) return;
    const line = Number.parseFloat(getComputedStyle(el).lineHeight) || 20;
    if (text.includes("\n") || el.scrollHeight > line * 1.6 + 8) {
      tallAt.current = text.length;
      setTall(true);
    }
  }, [text, tall]);
  const [dropping, setDropping] = useState(false);
  const canAttach = host.files && host.live;
  const sources = useMemo(
    () => ({
      room,
      commands: host.commands && (() => host.commands!(pane)),
      files: host.findFiles && ((query: string) => host.findFiles!(pane, query)),
    }),
    [room, host, pane],
  );
  const mentions = useComposerMenu(sources, text, caret, (completed, at) => {
    setText(completed);
    setCaret(at);
    requestAnimationFrame(() => {
      box.current?.focus();
      box.current?.setSelectionRange(at, at);
    });
  });
  // "New room" in the sidebar: start a mention in this thread's box.
  const asks = useSyncExternalStore(mentionAsks.subscribe, mentionAsks.count);
  useEffect(() => {
    if (!room || !takeMention(pane)) return;
    const next = withMention(box.current?.value ?? "");
    setText((draft) => withMention(draft));
    setCaret(next.length);
    requestAnimationFrame(() => {
      box.current?.focus();
      box.current?.setSelectionRange(next.length, next.length);
    });
  }, [asks, pane, room]);
  const [preview, setPreview] = useState<{ file: PreviewSelection | null; attempt: number } | null>(null);
  const previewTrigger = useRef<HTMLButtonElement | null>(null);
  const shownPreview = host.files ? preview : null;
  useLayoutEffect(() => {
    if (!shownPreview && previewTrigger.current) {
      previewTrigger.current.focus({ preventScroll: true });
      previewTrigger.current = null;
    }
  }, [shownPreview]);

  function showPreview(file: PreviewSelection | null, trigger: HTMLButtonElement) {
    previewTrigger.current = trigger;
    setPreview((current) => ({ file, attempt: (current?.attempt ?? 0) + 1 }));
  }

  // Events from the last cursor on; again after every reconnect.
  const live = host.live;
  // A jump to older history subscribes again from there (a new `gen`); a
  // full older window stops following the agent (`paused`).
  const gen = useSyncExternalStore(host.logs.subscribe, () => host.logs.gen(pane));
  const paused = log?.paused === true;
  const refusal = useSyncExternalStore(host.logs.subscribe, () => host.logs.error(pane));
  useEffect(() => {
    if (!live || paused) return;
    const h = hostRef.current;
    h.subscribe(pane);
    return () => h.unsubscribe(pane);
  }, [live, pane, paused, gen]);

  // Follow new output unless the reader scrolled up, or scroll to the event
  // a search result points at once it is loaded.
  const target = log?.target;
  const memoryNotice = agent.memory_notice;
  useEffect(() => {
    const el = list.current;
    if (!el) return;
    if (target === undefined) {
      if (stick.current) el.scrollTop = el.scrollHeight;
      return;
    }
    const events = log?.events ?? [];
    const found = el.querySelector<HTMLElement>(`[data-event="${target}"], [data-result="${target}"]`);
    if (found) {
      if (found instanceof HTMLDetailsElement) found.open = true;
      stick.current = false;
      found.scrollIntoView({ block: "center" });
      found.classList.remove("flash");
      void found.offsetWidth;
      found.classList.add("flash");
      hostRef.current.logs.reached(pane);
    } else if (paused || (events.length > 0 && events[events.length - 1].id >= target)) {
      hostRef.current.logs.reached(pane);
    }
  }, [items, target, paused, log, pane, memoryNotice?.id]);

  // Every attachment has to be through, or removed: none is dropped silently.
  const waiting = attached.list.some((a) => !a.path);
  // The brief turn runs: a prompt now would land in it, the daemon refuses it.
  const briefing = agent.brief?.state === "writing";
  const sendable = !waiting && !briefing && (text.trim() !== "" || attached.list.length > 0);
  const queues = composerQueues(agent);

  // Dictated text (#63) goes into the box; sent at once only if the setting says so.
  const [dictated, setDictated] = useState(false);
  const autoSend = useRef(false);
  const dictation = useDictation(host.live, (spoken) => {
    setText((box) => appended(box, spoken));
    setDictated(true);
    autoSend.current = dictationPrefs.get().send;
  });
  const dictationKey = useDictationKeys(dictation);
  // Back to the box after dictating; a touch screen keeps its keyboard closed.
  const wasDictating = useRef(false);
  useEffect(() => {
    if (wasDictating.current && !dictation.active && matchMedia("(pointer: fine)").matches) box.current?.focus();
    wasDictating.current = dictation.active;
  }, [dictation.active]);
  useEffect(() => {
    if (!dictated || !autoSend.current) return;
    autoSend.current = false;
    void send();
  });

  async function send(event?: FormEvent) {
    event?.preventDefault();
    if (!sendable || sending || dictation.active) return;
    const files = attached.list;
    setSending(true);
    setError(null);
    host.logs.release(pane);
    const message = withAttachments(text, files);
    // A message naming profiles goes to them; the thread shows their replies.
    const handles = room && text.includes("@") ? mentionedHandles(text, await room.profiles()) : [];
    // While a turn runs (or others wait), it joins the queue (#80).
    const failed = handles.length
      ? await room!.say(pane, handles, message)
      : failure(await (queues ? host.queue(pane, { action: "add", text: message }) : host.prompt(pane, message)));
    setSending(false);
    if (failed) setError(failed);
    else {
      setText("");
      setDictated(false);
      attached.remove(files.map((a) => a.key));
    }
  }

  function dragOver(event: DragEvent) {
    if (!canAttach || !carriesFiles(event.dataTransfer)) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = "copy";
    setDropping(true);
  }

  function drop(event: DragEvent) {
    if (!canAttach || !carriesFiles(event.dataTransfer)) return;
    event.preventDefault();
    setDropping(false);
    attached.add(Array.from(event.dataTransfer.files));
  }

  // A pasted screenshot or file becomes an attachment; text pastes as text.
  function paste(event: ClipboardEvent<HTMLTextAreaElement>) {
    const { files } = event.clipboardData;
    if (!canAttach || !files.length || event.clipboardData.getData("text/plain").trim()) return;
    event.preventDefault();
    attached.add(Array.from(files));
  }

  function key(event: KeyboardEvent<HTMLTextAreaElement>) {
    if (dictationKey(event) || mentions.key(event)) return;
    if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent.isComposing) {
      event.preventDefault();
      void send();
    }
    // Shift+Tab cycles the safe modes, as in Claude Code; Bypass only from the picker.
    if (event.key === "Tab" && event.shiftKey && host.live) {
      event.preventDefault();
      void host.setMode(pane, nextSafeMode(agent.provider, agent.permission_mode), false).then(setError);
    }
    // Esc stops a working agent, as in the provider's own CLI.
    if (event.key === "Escape" && agent.busy && host.live) {
      event.preventDefault();
      void host.interrupt(pane);
    }
  }

  // The live working row: since when, and the tool that runs right now.
  const since = useWorkingSince(agent.busy);
  const runningTool = agent.busy
    ? [...items].reverse().find((i): i is Extract<Item, { type: "tool" }> => i.type === "tool" && !i.result)
    : undefined;

  const open = new Set(agent.pending.map((p) => p.request_id));
  // Widgets (#37) answer only from the latest reply, while the agent waits.
  const latestReply = useMemo(() => {
    for (let i = items.length - 1; i >= 0; i--) {
      if (items[i]!.type === "user") return null;
      const item = items[i]!;
      if (item.type === "text") return item.inherited ? null : item.id;
    }
    return null;
  }, [items]);
  const [answered, setAnswered] = useState<number | null>(null);
  const answering = useRef<number | null>(null);
  const widgetAnswer = useMemo<WidgetAnswer | null>(() => (
    host.live && !agent.busy && latestReply !== null && answered !== latestReply ? {
      async send(text) {
        // One answer per reply, even with two quick clicks on two widgets.
        if (answering.current === latestReply) return "This reply is already being answered.";
        answering.current = latestReply;
        hostRef.current.logs.release(pane);
        const failed = failure(await hostRef.current.prompt(pane, text));
        if (failed) answering.current = null;
        else setAnswered(latestReply);
        return failed;
      },
    } : null), [host.live, agent.busy, pane, latestReply, answered]);
  // A finished tool or turn may have changed the file in the preview (#37).
  const lastStep = useMemo(() => {
    const events = log?.events ?? [];
    for (let i = events.length - 1; i >= 0; i--) {
      if (events[i]!.kind === "tool_result" || events[i]!.kind === "turn_end") return events[i]!.id;
    }
    return 0;
  }, [log]);

  async function trust() {
    setError(null);
    const failed = failure(await host.trust(pane));
    if (failed) setError(failed);
  }

  const [switching, setSwitching] = useState(false);
  async function handoff(provider: string) {
    setError(null);
    setSwitching(true);
    const failed = failure(await host.handoff(pane, provider));
    setSwitching(false);
    if (failed) setError(failed);
  }
  const offer = (provider: string) => (
    <button
      key={provider}
      type="button"
      className="button primary"
      disabled={!host.live || switching}
      onClick={() => void handoff(provider)}
    >
      Continue on {providerName(provider)}
    </button>
  );
  const back = (agent.parked ?? []).filter((p) => p !== agent.provider);
  async function resume() {
    setError(null);
    setSwitching(true);
    const failed = failure(await host.resume(pane));
    setSwitching(false);
    if (failed) setError(failed);
  }
  const resumeNow = (
    <button key="resume" type="button" className="button quiet" disabled={!host.live || switching} onClick={() => void resume()}>
      Resume now
    </button>
  );

  const chat = (
    <div
      className={`chat${dropping ? " dropping" : ""}`}
      data-agent={agent.id}
      onDragEnter={dragOver}
      onDragOver={dragOver}
      onDragLeave={(e) => {
        if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setDropping(false);
      }}
      onDrop={drop}
    >
      {agent.untrusted === true && (
        <div className="trust-banner" role="status">
          <span>
            {agent.provider === "codex"
              ? "This folder is not trusted in perch: Codex runs read-only, without its .codex/config.toml, hooks and exec policies."
              : agent.provider === "acp"
              ? "This folder is not trusted in perch: perch refuses the agent's file writes and asks for every edit."
              : "Project settings of this folder are not loaded (hooks, permission rules, MCP servers): it is not trusted in perch."}
          </span>
          <button type="button" className="button" disabled={!host.live} onClick={() => void trust()}>
            Trust folder
          </button>
        </div>
      )}
      {refusal !== undefined && (
        <div className="history-banner" role="alert">
          <span className="error">{refusal}</span>
          <button type="button" className="button quiet" onClick={() => host.logs.dismiss(pane)}>
            Dismiss
          </button>
        </div>
      )}
      {log?.anchor !== undefined && (
        <div className="history-banner" role="status">
          <span className="muted">
            Older history from event {log.anchor}
            {paused ? `, the next ${log.events.length} events` : ""}
          </span>
          <button type="button" className="button quiet" onClick={() => host.logs.release(pane)}>
            Back to latest
          </button>
        </div>
      )}
      <div
        className="chat-log"
        ref={list}
        onScroll={(e) => {
          const el = e.currentTarget;
          stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 40;
        }}
      >
        {items.length === 0 && <p className="empty muted">Ask {agent.provider} something.</p>}
        {items.map((item) => (
          <ChatItem
            key={item.id}
            item={item}
            parked={item.type === "limit" && agent.limit?.event === item.id ? agent.limit : undefined}
            files={
              host.files && item.type === "tool" && item.result && !item.result.error
                ? { pane, paths: touchedFiles(item.name, item.input, meta.cwd), onPreview: showPreview }
                : undefined
            }
            host={host}
            forkControls={forkControls(item)}
            reply={item.id === latestReply ? widgetAnswer : null}
            settle={
              item.id === items.at(-1)?.id && host.thread && !agent.settled && canPutAside(agent)
                ? () => host.thread?.(meta, "settle")
                : undefined
            }
            open={item.type === "permission" && open.has(str(item.event.request_id))}
            answer={
              item.type === "permission" && open.has(str(item.event.request_id))
                ? permissions?.render?.(meta, str(item.event.request_id))
                : item.type === "limit" && agent.limit?.event === item.id
                  ? [
                      ...((item.event.offer as unknown[] | undefined) ?? [])
                        .filter((p): p is string => typeof p === "string")
                        .map(offer),
                      resumeNow,
                    ]
                  : null
            }
          />
        ))}
        {agent.memory_notice && !log?.anchor && (
          <MemoryCard key={agent.memory_notice.id} notice={agent.memory_notice} pane={pane} live={host.live} send={host.memory} />
        )}
        {agent.busy && since !== null && agent.pending.length === 0 && (
          <div className="working-row" role="status" aria-live="polite">
            <span className="spin-ring" aria-hidden="true" />
            <span className="strong">
              {runningTool ? visible(runningTool.name) : briefing ? "Writing handoff brief" : "Working"}
            </span>
            {runningTool && <span className="mono faint working-what">{inputSummary(runningTool.input, runningTool.name)}</span>}
            <span className="faint working-time">{elapsed(since)}</span>
            <span className="spacer" />
            <span className="faint working-esc">
              <kbd>Esc</kbd> to stop
            </span>
          </div>
        )}
      </div>
      {back.length > 0 && !agent.limit && !agent.busy && (
        <div className="switch-back">
          <span className="muted">Runs on {providerName(agent.provider)} now.</span>
          {back.map((p) => (
            <button
              key={p}
              type="button"
              className="button quiet"
              disabled={!host.live || switching}
              title={`Resume ${providerName(p)}'s own session with what happened since`}
              onClick={() => void handoff(p)}
            >
              Switch back to {providerName(p)}
            </button>
          ))}
        </div>
      )}
      {room && <RoomStatus members={room.members(pane)} open={(id) => host.openPane(id)} />}
      <ContinueBar meta={meta} host={host} />
      <QueueCards agent={agent} live={host.live} act={(action) => host.queue(pane, action)} />
      <form className={tall ? "composer is-tall" : "composer"} onSubmit={send}>
        <ComposerMenu menu={mentions} />
        <AttachmentList list={attached.list} onRemove={(key) => attached.remove([key])} />
        {host.files && (
          <>
            <button
              type="button"
              className="icon-btn attach"
              aria-label="Attach files"
              title="Attach files (or drop or paste them)"
              disabled={!canAttach}
              onClick={() => picker.current?.click()}
            >
              <Icon name="paperclip" />
            </button>
            <input
              ref={picker}
              type="file"
              multiple
              hidden
              onChange={(e) => {
                attached.add(Array.from(e.target.files ?? []));
                e.target.value = "";
              }}
            />
            <button type="button" className="icon-btn preview-button" aria-label="Preview a file"
              title="Preview a file from this folder" onClick={(event) => showPreview(null, event.currentTarget)}>
              <Icon name="eye" />
            </button>
          </>
        )}
        {dictation.active && <DictationPanel dictation={dictation} />}
        <textarea
          hidden={dictation.active}
          ref={box}
          data-k="composer"
          value={text}
          onPaste={paste}
          rows={Math.min(6, Math.max(1, text.split("\n").length))}
          onChange={(e) => {
            setText(e.target.value);
            setCaret(e.target.selectionStart);
          }}
          onSelect={(e) => setCaret(e.currentTarget.selectionStart)}
          onKeyDown={key}
          placeholder={
            briefing
              ? "Writing the handoff brief: Stop it to send something else"
              : queues
                ? "Queue a message for after this turn"
                : agent.running
                ? `Message ${agent.provider}`
                : `Message ${agent.provider} (restarts it)`
          }
          aria-label={`Prompt for ${meta.title}`}
          enterKeyHint="send"
        />
        <ModePicker
          provider={agent.provider}
          mode={agent.permission_mode}
          variant="chip"
          disabled={!host.live}
          cwd={meta.cwd}
          onPick={(mode, confirm) => host.setMode(pane, mode, confirm)}
        />
        <ModelPicker
          provider={agent.provider}
          choice={{ model: agent.picked_model ?? null, effort: agent.effort ?? null }}
          disabled={!host.live}
          onPick={async (choice) => {
            const error = await host.setModel(pane, choice);
            if (!error) rememberChoice(agent.provider, choice);
            return error;
          }}
        />
        {agent.busy && (
          <button type="button" className="button" disabled={!host.live} onClick={() => void host.interrupt(pane)}>
            Stop
          </button>
        )}
        <MicButton dictation={dictation} disabled={!host.live} />
        <button type="submit" className="send" aria-label={queues ? "Queue" : "Send"} title={queues ? "Queue (Enter)" : "Send (Enter)"}
          disabled={!host.live || sending || !sendable || dictation.active}>
          <Icon name="arrowUp" />
        </button>
        {dictated && text !== "" && !dictation.active && (
          <p className="dict-note faint">
            <Icon name="mic" />
            dictated, edit before sending
          </p>
        )}
      </form>
      {(error ?? dictation.error) && (
        <p className="error chat-error" role="status">
          {error ?? visible(dictation.error!)}
          {!error && <InstallOffer dictation={dictation} />}
        </p>
      )}
      {dropping && (
        <div className="drop-hint" aria-hidden="true">
          Drop to attach
        </div>
      )}
    </div>
  );
  return (
    <div className="chat-surface">
      {chat}
      <PlanPanel agent={agent} />
      {shownPreview && (
        <FilePreview key={shownPreview.attempt} pane={pane} folder={meta.cwd} file={shownPreview.file}
          activity={host.live ? { step: lastStep, busy: agent.busy } : undefined}
          onSelect={(file) => setPreview({ file, attempt: shownPreview.attempt + 1 })}
          onClose={() => setPreview(null)} />
      )}
    </div>
  );
}

/** "Continued in" / "Continued from": the other thread, opened on a click
 * while it is still open. Its title is the agent's pane title: text only. */
function ThreadLink({ item, host }: { item: Extract<Item, { type: "link" }>; host: AgentHost }) {
  const e = item.event;
  const to = e.kind === "continued_to";
  const other = host.paneOf(str(e.agent));
  const title = visible(str(e.title));
  const provider = providerName(str(e.provider));
  const name = title.toLowerCase().includes(provider.toLowerCase()) ? title : `${title}, ${provider}`;
  const at = typeof e.ts === "number" ? new Date(e.ts).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }) : "";
  const link =
    other !== null ? (
      <button type="button" className="link-btn" onClick={() => host.openPane(other)}>
        {name}
      </button>
    ) : (
      <b title="That thread is closed">{name}</b>
    );
  return (
    <div className={`thread-link ${to ? "to" : "from"}`} data-event={item.id} role="separator">
      {to ? (
        <>
          Continued in {link} &rarr;
          <span className="faint">{at ? `${at}, ` : ""}with its handoff brief. This thread is settled.</span>
        </>
      ) : (
        <>
          &larr; Continued from {link}
          <span className="faint">its brief is the first message; the old thread is under Settled</span>
        </>
      )}
    </div>
  );
}

/** Above the composer (17, 18): the context meter turned amber past the
 * threshold with the offer to continue, then the brief while it is asked for,
 * written and ready. */
function ContinueBar({ meta, host }: { meta: PaneMeta; host: AgentHost }) {
  const agent = meta.agent!;
  const used = contextPercent(agent.meters);
  const brief = agent.brief;
  // Ticks every second while the brief is written, for its timer.
  useNow(brief?.state === "writing" ? brief.since_ms : undefined);
  const [asking, setAsking] = useState(false);
  const [error, setError] = useState<string | null>(null);
  if (!brief && !offersContinue(agent, used)) return null;
  const m = agent.meters;
  const at = m?.compact_at && m.context_window ? Math.round((m.compact_at / m.context_window) * 100) : null;

  async function ask() {
    setAsking(true);
    setError(null);
    const failed = failure(await host.brief(meta.id));
    setAsking(false);
    if (failed) setError(failed);
  }

  return (
    <div className="continue-bar" role="status" aria-live="polite">
      {used !== null && (
        <span className={`continue-ctx${pastContinueAt(agent, used) ? " warn" : ""}`}>ctx {used}%</span>
      )}
      {!brief && (
        <>
          <span className="continue-note">
            {at !== null ? `auto-compacts at ~${at}%, ` : ""}a fresh thread keeps more detail
          </span>
          <span className="spacer" />
          <button type="button" className="button" disabled={!host.live || asking} onClick={() => void ask()}>
            Continue in new thread
          </button>
        </>
      )}
      {brief?.state === "waiting" && (
        <>
          <span className="spacer" />
          <span className="continue-live">
            <span className="sd working" aria-hidden="true" />
            Handoff brief after this turn
          </span>
        </>
      )}
      {brief?.state === "writing" && (
        <>
          <span className="spacer" />
          <span className="continue-live">
            <span className="sd working" aria-hidden="true" />
            Writing handoff brief
            <span className="faint num">{elapsed(brief.since_ms)}</span>
          </span>
        </>
      )}
      {brief?.state === "ready" && (
        <>
          <span className="continue-note">Handoff brief ready: it opens as a draft, nothing is sent</span>
          <span className="spacer" />
          <button type="button" className="button primary" onClick={() => host.continueIn(meta.id)}>
            Open in new thread
          </button>
        </>
      )}
      {error && <span className="error">{error}</span>}
    </div>
  );
}

function ChatItem({
  item,
  host,
  open,
  answer,
  parked,
  files,
  settle,
  forkControls,
  reply,
}: {
  item: Item;
  host: AgentHost;
  open: boolean;
  answer: React.ReactNode;
  /** The pane's current parking, shown under its own `limit` event. */
  parked?: AgentLimit;
  files?: { pane: PaneId; paths: string[]; onPreview(file: PreviewSelection, trigger: HTMLButtonElement): void };
  /** Settle the thread (#32), offered on the done card that ends it. */
  settle?: () => void;
  forkControls?: React.ReactNode;
  /** Where this reply's widgets send answers (#37); null keeps them inert. */
  reply?: WidgetAnswer | null;
}) {
  switch (item.type) {
    case "user": {
      const bubble = <div className="msg user" data-event={item.id}>{visible(item.text)}</div>;
      return forkControls ? <div className="fork-user">{bubble}{forkControls}</div> : bubble;
    }
    case "text":
      return (
        <div className="msg assistant md" data-event={item.id}>
          <WidgetContext.Provider value={reply ?? null}>
            <Markdown text={visible(item.text)} />
          </WidgetContext.Provider>
        </div>
      );
    case "ask":
      return <RoomAsk id={item.id} text={item.text} to={item.to} />;
    case "reply": {
      const pane = host.paneOf(item.agent);
      return (
        <RoomReply
          id={item.id}
          from={item.from}
          text={item.text}
          failed={item.failed}
          open={pane === null ? undefined : () => host.openPane(pane)}
        />
      );
    }
    case "reasoning":
      return <div className="msg reasoning muted" data-event={item.id}>{visible(item.text)}</div>;
    case "tool": {
      const card = (
        <details
          className={`tool${item.result?.error ? " failed" : ""}`}
          data-event={item.id}
          data-result={item.result?.id}
        >
          <summary>
            <span className="tool-name">{visible(item.name)}</span>
            <span className="tool-what">{inputSummary(item.input, item.name)}</span>
            <span className="tool-state muted">{item.result ? (item.result.error ? "error" : "done") : "running"}</span>
          </summary>
          <pre className="tool-input">{prettyJson(item.input)}</pre>
          {item.result && <pre className="tool-output">{visible(item.result.text) || "(no output)"}</pre>}
        </details>
      );
      if (!files?.paths.length) return card;
      return (
        <div className="tool-with-files">
          {card}
          <FileLinks {...files} cards={createsFiles(item.name, item.input)} />
        </div>
      );
    }
    case "permission":
      return <PermissionCard event={item.event} decision={item.decision} open={open} answer={answer} />;
    case "turn": {
      const e = item.event;
      const failed = e.is_error === true;
      const time = typeof e.duration_ms === "number" ? took(e.duration_ms) : null;
      // Cost and the session id sit in the pane header, not in the chat.
      if (failed || item.files === 0) {
        const parts = [failed ? "turn failed" : "done", ...(time ? [time] : [])];
        return <div className={`turn${failed ? " failed" : ""}`} data-event={item.id}>
          {parts.join(" · ")}
          {forkControls && <div className="fork-actions">{forkControls}</div>}
        </div>;
      }
      return (
        <div className="done-card" data-event={item.id}>
          <div className="done-head">{time ? `Done in ${time}` : "Done"}</div>
          <div className="done-stats">{item.files === 1 ? "1 file edited" : `${item.files} files edited`}</div>
          {(settle || forkControls) && (
            <div className="done-actions fork-actions">
              {settle && <button type="button" className="button quiet" title="Done for now: folds under Settled" onClick={settle}>
                <Icon name="check" />
                Settle
              </button>}
              {forkControls}
            </div>
          )}
        </div>
      );
    }
    case "notice":
      return <div className={`notice ${item.level}`} data-event={item.id}>{visible(item.text)}</div>;
    case "session":
      // The session id and model live in the pane header.
      return null;
    case "limit": {
      const e = item.event;
      const when = resetsAt(e.resets_at);
      return (
        <div className="limit" data-event={item.id} role="status">
          <p>
            <strong>{providerName(str(e.provider))} hit its usage limit.</strong>
            {when ? ` It resets ${when}.` : ""} Continue this thread on another provider, or wait and send again.
          </p>
          {parked && (
            <p className="parked-note">
              {parked.resume_at
                ? `Parked: perch resumes this session ${resetsAt(parked.resume_at)}.`
                : "Parked: Resume now continues this session once the limit has reset."}
            </p>
          )}
          {answer && <div className="limit-actions">{answer}</div>}
        </div>
      );
    }
    case "compaction": {
      const e = item.event;
      const sizes = compactionSizes(e.pre_tokens, e.post_tokens, e.context_window);
      return (
        <div className="handoff compaction" data-event={item.id} role="separator">
          <span>
            {compactedHow(e.trigger)}
            {sizes && <span className="muted"> · {sizes}</span>}
          </span>
        </div>
      );
    }
    case "model": {
      // Model ids and efforts are text, checked by the daemon; shown as text.
      const e = item.event;
      const label = choiceLabel({ model: str(e.to) || null, effort: str(e.effort) || null });
      return (
        <div className="mode-mark" data-event={item.id} role="separator">
          <Icon name="sliders" />
          Model: {label}
          <span className="faint">from the next turn on</span>
        </div>
      );
    }
    case "mode": {
      const e = item.event;
      const provider = str(e.provider);
      const to = str(e.to);
      if (to === BYPASS) {
        const at = typeof e.ts === "number" ? new Date(e.ts).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }) : "";
        return (
          <div className="mode-mark is-bypass" data-event={item.id} role="separator">
            <Icon name="alert" />
            Bypass on
            <span className="faint">{at ? `${at}, ` : ""}every tool runs without asking</span>
          </div>
        );
      }
      return (
        <div className="mode-mark" data-event={item.id} role="separator">
          <Icon name="shield" />
          Mode changed: {modeLabel(provider, str(e.from))} &rarr; {modeLabel(provider, to)}
          <span className="faint">
            {str(e.from) === BYPASS
              ? "Bypass is off; the agent restarts without it between turns"
              : "from the next tool call on; a running command is not affected"}
          </span>
        </div>
      );
    }
    case "brief": {
      const e = item.event;
      if (e.state === "ready") {
        return (
          <details className="brief-card" data-event={item.id}>
            <summary>
              <Icon name="file" />
              <span className="brief-label">Handoff brief</span>
              <span className="faint">
                {e.truncated === true ? "cut to its first 16 KB, " : ""}written by the agent, opens as the new thread's draft
              </span>
            </summary>
            <pre className="brief-text">{visible(str(e.text))}</pre>
          </details>
        );
      }
      return (
        <div className="notice warn" data-event={item.id}>
          {e.state === "cancelled" ? "Handoff brief cancelled" : "No handoff brief"}
          {str(e.reason) ? `: ${visible(str(e.reason))}` : ""}
        </div>
      );
    }
    case "link":
      return <ThreadLink item={item} host={host} />;
    case "handoff": {
      const e = item.event;
      return (
        <div className="handoff" data-event={item.id} role="separator">
          <span>
            {e.resumed === true ? "Back on" : "Continued on"} {providerName(str(e.to))}
            <span className="muted">
              {" "}
              · from {providerName(str(e.from))}
              {e.auto === true ? " · automatic fallback" : ""}
              {e.resumed === true ? " · its own session resumed" : ""}
            </span>
          </span>
        </div>
      );
    }
  }
}

const decisionLabel: Record<string, string> = {
  allow: "Allowed",
  always: "Always allowed",
  deny: "Denied",
  lost: "Lost: the agent stopped while this was open",
};

/** A readable label for one of Claude's `permission_suggestions`, or Codex's
 * "for this session" approval, saying what it covers for request `tool`. */
export function suggestionLabel(s: unknown, tool = ""): string {
  return visible(rawSuggestionLabel(s, tool));
}

function rawSuggestionLabel(s: unknown, tool: string): string {
  const o = (s && typeof s === "object" ? s : {}) as Record<string, unknown>;
  const where = str(o.destination) || "session";
  switch (o.type) {
    case "addRules":
    case "replaceRules": {
      const rules = Array.isArray(o.rules) ? o.rules : [];
      const names = rules.map((r) => {
        const rule = (r && typeof r === "object" ? r : {}) as Record<string, unknown>;
        const tool = str(rule.toolName) || "?";
        return str(rule.ruleContent) ? `${tool}(${str(rule.ruleContent)})` : tool;
      });
      return `${str(o.behavior) || "allow"} ${names.join(", ")} (${where})`;
    }
    case "addDirectories":
      return `add directory ${(Array.isArray(o.directories) ? o.directories : []).map(str).join(", ")} (${where})`;
    case "setMode":
      return `switch to ${str(o.mode)} mode (${where})`;
    case "acpAllowAlways":
      return "allow this always, as the agent offers it";
    case "acceptForSession":
      // What Codex's session approval cache covers per request type.
      if (tool === "shell") return "allow this command now and again without asking until the Codex session ends";
      if (tool === "apply_patch") return "allow these changes and later changes to the same files without asking until the Codex session ends";
      return "allow this request now and similar ones without asking until the Codex session ends";
    default:
      return inputSummary(s);
  }
}

/** The open request as the `permission` event it came from. */
export function pendingEvent(p: PendingPermission): AgentEvent {
  return { ...p, id: p.event, ts: 0, kind: "permission" };
}

export type Answer = (
  pending: PendingPermission,
  decision: AgentDecision,
  suggestion?: number,
  message?: string,
  /** The view showed the whole input (see `PendingPermission.needs_review`). */
  fullView?: boolean,
) => Promise<ReplyResult>;

/** Whether a view that shows only a summary of the input may offer Allow:
 * only when that summary is all of it. */
export function quickAllow(pending: PendingPermission): boolean {
  return pending.needs_review !== true && pending.truncated !== true && summaryShowsAll(pending.tool_name, pending.input);
}

/** Allow / Deny (with an optional reason) / Always allow (with the rule to
 * remember) for one open request. `fullView`: the card above shows the whole
 * input; without it, requests whose summary can hide something offer only
 * Deny and Open. */
export function PermissionAnswer({
  pending,
  live,
  answer,
  fullView = false,
  open,
}: {
  pending: PendingPermission;
  live: boolean;
  answer: Answer;
  fullView?: boolean;
  open?: () => void;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [reason, setReason] = useState("");
  const [denying, setDenying] = useState(false);
  const [pick, setPick] = useState(0);
  const suggestions = pending.suggestions;

  async function send(decision: AgentDecision, suggestion?: number, message?: string) {
    setBusy(true);
    setError(null);
    const failed = failure(await answer(pending, decision, suggestion, message, fullView));
    setBusy(false);
    if (failed) setError(failed);
  }

  const off = !live || busy;
  const canAllow = fullView || quickAllow(pending);
  return (
    <div className="permission-actions" data-request={pending.request_id}>
      {!canAllow && (
        <p className="muted review-note">
          The summary doesn't show all of this request: open the agent to see all of it before allowing.
        </p>
      )}
      <div className="row">
        {canAllow ? (
          <button type="button" className="button primary" disabled={off} onClick={() => void send("allow")}>
            Allow
          </button>
        ) : (
          open && (
            <button type="button" className="button primary" onClick={open}>
              Open to review
            </button>
          )
        )}
        <button
          type="button"
          className="button deny"
          disabled={off}
          onClick={() => (denying ? void send("deny", undefined, reason.trim() || undefined) : setDenying(true))}
        >
          Deny
        </button>
        {canAllow && suggestions.length > 0 && (
          <button
            type="button"
            className="button"
            disabled={off}
            title={suggestionLabel(suggestions[pick], pending.tool_name)}
            onClick={() => void send("always", pick)}
          >
            Always allow
          </button>
        )}
      </div>
      {canAllow && suggestions.length > 1 && (
        <select
          value={pick}
          onChange={(e) => setPick(Number(e.target.value))}
          aria-label="What to always allow"
          disabled={off}
        >
          {suggestions.map((s, i) => (
            <option key={i} value={i}>
              {suggestionLabel(s, pending.tool_name)}
            </option>
          ))}
        </select>
      )}
      {canAllow && suggestions.length === 1 && <p className="muted always-what">Always: {suggestionLabel(suggestions[0], pending.tool_name)}</p>}
      {denying && (
        <form
          className="row"
          onSubmit={(e) => {
            e.preventDefault();
            void send("deny", undefined, reason.trim() || undefined);
          }}
        >
          <input
            value={reason}
            maxLength={2048}
            onChange={(e) => setReason(e.target.value)}
            placeholder="Reason for the agent (optional)"
            aria-label="Reason for denying"
            autoFocus
          />
          <button type="submit" className="button" disabled={off}>
            Send deny
          </button>
        </form>
      )}
      {error && <p className="error">{error}</p>}
    </div>
  );
}

export function PermissionCard({
  event,
  decision,
  open,
  answer,
}: {
  event: AgentEvent;
  decision?: string;
  open: boolean;
  answer?: React.ReactNode;
}) {
  // When a summary can hide part of the input, the whole input is shown,
  // not folded away: Allow in this card means "allow what you see here".
  const review = event.needs_review === true;
  const tool = str(event.tool_name);
  const changes = codexChanges(tool, event.input);
  const main = changes === null ? mainText(event.input) : null;
  const multiline = main !== null && /[\r\n]/.test(main);
  const input = (event.input && typeof event.input === "object" ? event.input : {}) as Record<string, unknown>;
  return (
    <div className={`permission${open ? " open" : ""}`} data-event={event.id} data-request={str(event.request_id)}>
      <div className="permission-head">
        <span className="tool-name">{visible(str(event.tool_name))}</span>
        <span className="tool-what">{inputSummary(event.input, tool)}</span>
      </div>
      {multiline && <pre className="tool-input command">{visible(main)}</pre>}
      {tool === "shell" && str(input.cwd) && (
        <p className="permission-path muted">
          in <code>{visible(str(input.cwd))}</code>
        </p>
      )}
      {tool === "shell" && input.network != null && (
        <p className="permission-path">
          network access <code>{prettyJson(input.network)}</code>
        </p>
      )}
      {changes?.map((c, i) => (
        <div className="change" key={i}>
          <p className="permission-path">
            {visible(c.kind || "change")} <code>{visible(c.path)}</code>
          </p>
          <pre className="tool-input diff">{visible(c.diff)}</pre>
        </div>
      ))}
      {str(event.description) && (
        <p className="permission-desc">
          <span className="muted">Agent's description: </span>
          {visible(str(event.description))}
        </p>
      )}
      {str(event.blocked_path) && (
        <p className="permission-path muted">
          path <code>{visible(str(event.blocked_path))}</code>
        </p>
      )}
      {review ? (
        <pre className="tool-input">{prettyJson(event.input)}</pre>
      ) : (
        <details>
          <summary className="muted">input</summary>
          <pre className="tool-input">{prettyJson(event.input)}</pre>
        </details>
      )}
      {open ? (answer ?? <p className="muted">Waiting for approval.</p>) : (
        <p className={`permission-decision ${decision ?? "pending"}`}>{decisionLabel[decision ?? ""] ?? "Answered"}</p>
      )}
    </div>
  );
}
