import { profilesOf } from "./mentions";
import { DictationEnv, DictationOffer, DictationShown } from "./dictate";
import { DictationInstall } from "./dictate-install";
import { archivedThreads, threadChoices } from "./threads";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { type AgentHost, AgentLogs, PermissionAnswer, visible } from "./agent";
import { Connection, type Status } from "./connection";
import { type ContinueDraft, continueDraft } from "./continuation";
import { Inbox, type InboxActions } from "./inbox";
import { WatcherApproval, type WatcherCreate, Watchers, waitingWatcherItems } from "./watchers";
import { Usage, resetTime, useNow } from "./usage-view";
import { usageRows } from "./usage";
import { desktopNotify } from "./tray";
import { useTray } from "./use-tray";
import { type Dismissal, activity, activityLabel, buildTree, dismissal, inboxItems, moreUrgent, workspaceOf } from "./model";
import { Overview } from "./overview";
import { type ScheduleActions, Schedules } from "./schedules";
import { Dialog, Palette, type PaletteItem, PauseAll, Settings } from "./palette";
import { canOpenSettings, isRecordingShortcut } from "./shortcuts";
import { type Action, type Binding, type Hit, detectHost, detectMac, hitFor, keymapFor, matchKey, shortcutLabel, stepThread } from "./keymap";
import { FindBar, KeysOverlay } from "./keys-overlay";
import { ChatMove } from "./chat-move";
import { SetupWizard, type SetupStep, setupDone } from "./setup";
import { shouldSubmitPairLink } from "./pair-code";
import { PairForm, Refused, defaultLabel, takePairCode } from "./pair";
import { Layout, type PaneHost } from "./panes";
import { parsePorts } from "./ports";
import { commandsOf, filesOf } from "./completions";
import { type Key, Phone, type PhoneView, ctrlChar, keyBytes } from "./phone";
import {
  OUTPUT,
  SNAPSHOT,
  type Command,
  type PaneId,
  type PaneMeta,
  type ThreadAction,
  type Presets,
  type ReplyResult,
  type Request,
  type CloseRefusal,
  type ScheduleMeta,
  type ScheduleSpec,
  type SearchHit,
  type WorkspaceMeta,
  type WatcherMeta,
  type WorktreeInfo,
  type WorktreeSpec,
  inputFrame,
  leaves,
  type ProviderUsage,
} from "./protocol";
import { usePrefs } from "./prefs";
import { Home, type HomeStart } from "./home";
import { Icon, type IconName, Logo } from "./icons";
import { SearchView } from "./search";
import { type DeskView, Sidebar, type SidebarProps, shortPath } from "./sidebar";
import { type WatchSelection, roomRows, watchRows } from "./side-rows";
import { askMention } from "./mention-ask";
import { useMemoryCount } from "./memory";
import { EnvStatus, Machines, useEnvironments } from "./env-view";
import { environmentLabel } from "./environments";
import { type TermEvents, Terminals } from "./terminal";
import { CloseWorkspace, NewWorktree } from "./worktree";
import { DiffPanel } from "./diff";
import type { PrInfo } from "./ship";
import { safeUrl } from "./ship-parse";
import { statusCounters } from "./status-counts";
import { FIELD_SELECTOR, keyboardUp, PHONE_QUERY, viewportVars } from "./viewport";

export function App() {
  const [pairLink, setPairLink] = useState(() => {
    const code = takePairCode();
    return code ? {
      code,
      autoSubmit: shouldSubmitPairLink(code, window.__PERCH_DESKTOP__?.pairOnLaunch === true),
    } : null;
  });
  const [name, setName] = useState(defaultLabel);
  const [session, setSession] = useState({ key: 0, home: false });
  useVisualViewport();

  useEffect(() => {
    const onHash = () => {
      const next = takePairCode();
      if (next) setPairLink({ code: next, autoSubmit: false });
    };
    window.addEventListener("hashchange", onHash);
    return () => window.removeEventListener("hashchange", onHash);
  }, []);

  if (pairLink) {
    return (
      <PairForm
        code={pairLink.code}
        autoSubmit={pairLink.autoSubmit}
        onPaired={(label) => {
          if (label) setName(label);
          setPairLink(null);
          setSession(({ key }) => ({ key: key + 1, home: pairLink.autoSubmit }));
        }}
      />
    );
  }
  return (
    <Session
      key={session.key}
      name={name}
      openHome={session.home}
      onRetry={() => setSession(({ key }) => ({ key: key + 1, home: false }))}
      onPaired={(label) => {
        setName(label);
        setSession(({ key }) => ({ key: key + 1, home: false }));
      }}
    />
  );
}

const coarse = window.matchMedia("(pointer: coarse)").matches;
const phoneQuery = window.matchMedia(PHONE_QUERY);

/** iOS keeps the layout viewport when the keyboard opens: pin the app to
 * the visual viewport so the composer and key bar sit right above the
 * keyboard (viewport.ts, 102). Runs for the whole app, the pairing form
 * included, so the values never go stale. */
function useVisualViewport() {
  useEffect(() => {
    const vv = window.visualViewport;
    if (!vv) return;
    const html = document.documentElement;
    let last = "";
    let width = 0;
    let tallest = 0;
    const update = () => {
      if (window.innerWidth !== width) {
        // Turned the phone: a new reference height.
        width = window.innerWidth;
        tallest = 0;
      }
      tallest = Math.max(tallest, window.innerHeight, vv.scale > 1.01 ? 0 : vv.height);
      const vars = viewportVars(vv);
      const kb = keyboardUp(vv, tallest);
      const next = `${vars["--vvh"]} ${vars["--vvt"]} ${kb}`;
      if (next === last) return; // scroll fires every frame while panning
      last = next;
      for (const [key, value] of Object.entries(vars)) html.style.setProperty(key, value);
      html.toggleAttribute("data-kb", kb);
    };
    update();
    vv.addEventListener("resize", update);
    vv.addEventListener("scroll", update);
    window.addEventListener("orientationchange", update);
    // Closing the keyboard: iOS can leave the page scrolled, which would
    // show a gap under the pinned app. Reset it once no field has focus.
    const blur = () =>
      requestAnimationFrame(() => {
        if (document.activeElement?.matches(FIELD_SELECTOR)) return;
        if (window.scrollX || window.scrollY) window.scrollTo(0, 0);
        update();
      });
    document.addEventListener("focusout", blur);
    return () => {
      vv.removeEventListener("resize", update);
      vv.removeEventListener("scroll", update);
      window.removeEventListener("orientationchange", update);
      document.removeEventListener("focusout", blur);
      html.style.removeProperty("--vvh");
      html.style.removeProperty("--vvt");
      html.removeAttribute("data-kb");
    };
  }, []);
}

function usePhone(): boolean {
  const [phone, setPhone] = useState(phoneQuery.matches);
  useEffect(() => {
    const change = () => setPhone(phoneQuery.matches);
    phoneQuery.addEventListener("change", change);
    return () => phoneQuery.removeEventListener("change", change);
  }, []);
  return phone;
}

/** Whether this window counts as looking at its pane. A phone that is only
 * watching never takes the PTY size: typing does (docs/v2-daemon.md). */
function windowFocused(): boolean {
  return !coarse && document.visibilityState === "visible" && document.hasFocus();
}

function notificationPermission(): NotificationPermission | "unsupported" {
  // The desktop app notifies natively; there is nothing to ask for.
  if (desktopNotify()) return "granted";
  return "Notification" in window ? Notification.permission : "unsupported";
}


const keyHost = detectHost();
const keyMac = detectMac();

/** App keys run in capture phase, before xterm sees them. The keymap (#111)
 * comes first; zoom and the desktop's tab keys follow. */
function useShortcuts(handlers: {
  bindings: readonly Binding[];
  action(hit: Hit, event: KeyboardEvent): void;
  zoom(steps: number): void;
  zoomReset(): void;
  desktop(event: KeyboardEvent): boolean;
}) {
  const ref = useRef(handlers);
  ref.current = handlers;
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (isRecordingShortcut(event.target)) return;
      const active = document.activeElement;
      const hit = matchKey(event, {
        host: keyHost,
        mac: keyMac,
        terminal: !!active?.closest(".xterm"),
        field: !!active?.matches("input, textarea, select, [contenteditable]:not([contenteditable=false])"),
        modal: document.querySelector('[aria-modal="true"]') !== null,
      }, ref.current.bindings);
      if (hit) {
        event.preventDefault();
        event.stopPropagation();
        if (!event.repeat || hit.action === "prev-thread" || hit.action === "next-thread") {
          ref.current.action(hit, event);
        }
        return;
      }
      if (!(event.ctrlKey || event.metaKey) || event.altKey || event.isComposing) return;
      let act: (() => void) | null = null;
      const key = event.key.toLowerCase();
      if (key === "=" || key === "+") act = () => ref.current.zoom(1);
      else if (key === "-" || key === "_") act = () => ref.current.zoom(-1);
      else if (key === "0") act = ref.current.zoomReset;
      if (!act && !ref.current.desktop(event)) return;
      event.preventDefault();
      event.stopPropagation();
      act?.();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, []);
}

interface SessionProps {
  name: string;
  openHome: boolean;
  onRetry(): void;
  onPaired(label: string): void;
}

function Session({ name, openHome, onRetry, onPaired }: SessionProps) {
  const phone = usePhone();
  const prefs = usePrefs();
  const bindings = useMemo(() => keymapFor(prefs.shortcuts), [prefs.shortcuts]);
  const [phoneView, setPhoneView] = useState<PhoneView>(openHome ? "home" : "inbox");
  const [deskView, setDeskView] = useState<DeskView>(openHome ? "home" : "panes");
  const [schedules, setSchedules] = useState<ScheduleMeta[] | null>(null);
  const [newSchedule, setNewSchedule] = useState(false);
  const [newWatcher, setNewWatcher] = useState<WatcherCreate | null>(null);
  // The watcher or schedule whose detail is open; null: all of them.
  const [watching, setWatching] = useState<WatchSelection | null>(null);
  const [clients, setClients] = useState<number | null>(null);
  const [watchers, setWatchers] = useState<WatcherMeta[] | null>(null);
  const [dialog, setDialog] = useState<
    "palette" | "settings" | "setup" | "worktree" | "close-ws" | "pause-all" | "dictation" | "shortcuts" | null
  >(null);
  const [setupAt, setSetupAt] = useState<SetupStep>("Agent accounts");
  const [presetsRev, setPresetsRev] = useState(0);
  // The workspace the close dialog is for, fixed when it opens.
  const [closingWs, setClosingWs] = useState<number | null>(null);
  const [repoTrusted, setRepoTrusted] = useState<boolean | null>(null);
  const [features, setFeatures] = useState<string[]>([]);
  const [chatsDir, setChatsDir] = useState<string | null>(null);
  // The chat pane whose folder is being turned into a workspace (#111).
  const [movingChat, setMovingChat] = useState<PaneId | null>(null);
  const [presets, setPresets] = useState<Presets | null>(null);
  const [pendingOpen, setPendingOpen] = useState<PaneId | null>(null);
  const expectSpawn = useRef(false);
  // Bumped by an explicit pick (palette, inbox, overview): focus that pane.
  const [picked, setPicked] = useState(0);
  const pickedPane = useRef<PaneId | null>(null);
  const [dismissed, setDismissed] = useState<Map<PaneId, Dismissal>>(new Map());
  const [ctrl, setCtrl] = useState(false);
  // The section Settings opens at (the tray's "Tray settings").
  const [settingsAt, setSettingsAt] = useState<string | null>(null);
  const ctrlRef = useRef(false);
  ctrlRef.current = ctrl;
  const [status, setStatus] = useState<Status>({ kind: "connecting" });
  const [env, setEnv] = useState("");
  const [usage, setUsage] = useState<ProviderUsage[]>([]);
  const [usageOpen, setUsageOpen] = useState<boolean | { confirm: string }>(false);
  const [files, setFiles] = useState(false);
  const [workspaces, setWorkspaces] = useState<WorkspaceMeta[]>([]);
  const [panes, setPanes] = useState<Map<PaneId, PaneMeta>>(new Map());
  const [wsId, setWsId] = useState<number | null>(null);
  const [focusByWs, setFocusByWs] = useState<Map<number, PaneId>>(new Map());
  const [permission, setPermission] = useState(notificationPermission);
  const [notice, setNotice] = useState<string | null>(null);
  // The home view's draft for continuing a thread (#57), and the panes whose
  // brief this window asked for: their draft opens once the brief is ready.
  const [draft, setDraft] = useState<ContinueDraft | null>(null);
  const askedBrief = useRef(new Set<PaneId>());

  const conn = useRef<Connection | null>(null);
  const layoutBox = useRef<HTMLDivElement>(null);
  const terms = useMemo(() => new Terminals(), []);
  const agentLogs = useMemo(() => new AgentLogs(), []);
  const nextId = useRef(1);
  const pending = useRef(new Map<number, (result: ReplyResult) => void>());

  const workspace = workspaces.find((w) => w.id === wsId);
  const [diffOpen, setDiffOpen] = useState(false);
  // Keymap state (#111): sidebar hidden, find bar, closed thread views, and a
  // bump that tells Home to open its folder list (chat: No folder picked).
  const [sideHidden, setSideHidden] = useState(false);
  const [findOpen, setFindOpen] = useState(false);
  const [closed, setClosed] = useState<PaneId[]>([]);
  const [homeKey, setHomeKey] = useState<{ chat: boolean } | null>(null);
  const mainBox = useRef<HTMLElement>(null);
  /** Pull requests seen per workspace, for the sidebar badge (#83). */
  const [prs, setPrs] = useState<Record<number, PrInfo>>({});
  const notePr = useCallback((ws: number, pr: PrInfo | null) => {
    setPrs((all) => {
      if (!pr) {
        if (!(ws in all)) return all;
        const { [ws]: _, ...rest } = all;
        return rest;
      }
      return { ...all, [ws]: pr };
    });
  }, []);
  const focused =
    workspace && panes.size
      ? (() => {
          const ids = leaves(workspace.root);
          const mine = focusByWs.get(workspace.id);
          if (mine !== undefined && ids.includes(mine)) return mine;
          return ids.includes(workspace.focus) ? workspace.focus : (ids[0] ?? null);
        })()
      : null;

  const view = useRef({ workspace, focused, phone });
  view.current = { workspace, focused, phone };

  const command = useCallback((cmd: Command): Promise<ReplyResult> => {
    const id = nextId.current++;
    return new Promise((resolve) => {
      if (!conn.current?.live) {
        resolve({ Err: "not connected" });
        return;
      }
      pending.current.set(id, resolve);
      conn.current.send({ t: "cmd", id, ...cmd });
    });
  }, []);

  const request = useCallback((req: Request): Promise<ReplyResult> => {
    const id = nextId.current++;
    return new Promise((resolve) => {
      if (!conn.current?.live) {
        resolve({ Err: "not connected" });
        return;
      }
      pending.current.set(id, resolve);
      conn.current.send({ t: "request", id, req });
    });
  }, []);

  // Set below, once openPane exists.
  const openPaneRef = useRef<(pane: PaneId) => void>(() => {});
  const scheduleActions: ScheduleActions = useMemo(() => {
    // Requests answer `{ok, error}` inside `Ok`.
    const outcome = (result: ReplyResult): string | null => {
      if ("Err" in result) return result.Err;
      const value = result.Ok as { ok?: boolean; error?: string } | null;
      return value?.ok ? null : (value?.error ?? "failed");
    };
    return {
      save: async (schedule) => outcome(await request({ op: "schedule_save", schedule })),
      remove: async (id, rev) => outcome(await request({ op: "schedule_delete", id, rev })),
      load: async (id) => {
        const result = await request({ op: "schedule_get", id });
        const error = outcome(result);
        if (error || !("Ok" in result)) return error ?? "failed";
        const schedule = (result.Ok as { schedule?: ScheduleSpec }).schedule;
        return schedule ?? "failed";
      },
      enable: async (id, enabled, rev) => outcome(await request({ op: "schedule_enable", id, enabled, rev })),
      runNow: async (id, rev) => {
        const result = await request({ op: "schedule_run", id, rev });
        const error = outcome(result);
        if (error || !("Ok" in result)) return error;
        const run = (result.Ok as { run?: { status?: string; reason?: string } }).run;
        return run?.status === "skipped" || run?.status === "failed" ? `Not started: ${run.reason ?? run.status}` : null;
      },
      open: (pane) => openPaneRef.current(pane),
    };
  }, [request]);

  // One report per layout change: every visible pane of the workspace.
  const sendResize = useCallback(() => {
    const { workspace } = view.current;
    const connection = conn.current;
    if (!workspace || !connection?.live) return;
    const ids = new Set(leaves(workspace.root));
    const sizes = terms
      .all()
      .filter((t) => ids.has(t.pane))
      .map((t) => ({ t, dims: t.proposed() }))
      .filter((s) => s.dims !== null);
    if (!sizes.length) return;
    const { t, dims } = sizes[0];
    const box = layoutBox.current?.getBoundingClientRect();
    const cellW = t.host.clientWidth / dims!.cols;
    const cellH = t.host.clientHeight / dims!.rows;
    const area =
      box && cellW > 0 && cellH > 0
        ? { width: Math.round(box.width / cellW), height: Math.round(box.height / cellH) }
        : { width: dims!.cols, height: dims!.rows };
    connection.send({
      t: "resize_report",
      ws: workspace.id,
      area,
      panes: sizes.map((s) => ({ id: s.t.pane, rows: s.dims!.rows, cols: s.dims!.cols })),
    });
  }, [terms]);

  const sendFocus = useCallback(() => {
    const pane = view.current.focused;
    if (pane === null) return;
    conn.current?.send({ t: "focus", pane, window_focused: windowFocused() });
  }, []);

  const events: TermEvents = useMemo(
    () => ({
      input: (id, data) => {
        // A sticky Ctrl from the phone key bar applies to the next typed key.
        if (ctrlRef.current && typeof data === "string") {
          const control = ctrlChar(data);
          setCtrl(false);
          ctrlRef.current = false;
          if (control) data = control;
        }
        conn.current?.sendBinary(inputFrame(id, data));
      },
      resync: (id) => conn.current?.send({ t: "subscribe", panes: [{ id }] }),
    }),
    [],
  );

  // The connection lives as long as this session.
  useEffect(() => {
    let timer: number | undefined;
    terms.onLayout = () => {
      window.clearTimeout(timer);
      timer = window.setTimeout(sendResize, 80);
    };
    const connection = new Connection(name, {
      status: setStatus,
      message(message) {
        switch (message.t) {
          case "welcome":
            terms.setMe(message.client_id);
            setEnv(message.env);
            setFiles(message.features?.includes("files") === true);
            setFeatures(message.features ?? []);
            setChatsDir(message.chats_dir ?? null);
            // Older daemons don't know the message; they would drop us.
            if (message.features?.includes("schedules")) conn.current?.send({ t: "schedule_subscribe" });
            else setSchedules(null);
            if (message.features?.includes("watchers")) conn.current?.send({ t: "watcher_subscribe" });
            else setWatchers(null);
            break;
          case "schedules":
            setSchedules(message.schedules);
            break;
          case "watchers":
            setWatchers(message.watchers);
            break;
          case "state":
            setWorkspaces(message.workspaces);
            setPanes(new Map(message.panes.map((p) => [p.id, p])));
            setUsage(message.usage ?? []);
            setClients(message.clients ?? null);
            break;
          case "snapshot_begin":
            terms
              .get(message.pane)
              ?.snapshotBegin(message.epoch, message.offset, message.rows, message.cols);
            break;
          case "size":
            terms.get(message.pane)?.size(message.epoch, message.rows, message.cols, message.owner);
            break;
          case "ring":
            notify(message.pane, message.title, message.message);
            break;
          case "agent_events":
            agentLogs.apply(message.pane, message.agent, message.reset, message.events);
            break;
          case "agent_refused":
            // Each pane says why, and subscribes again when it may.
            for (const pane of message.panes) agentLogs.refused(pane, message.message);
            break;
          case "spawned":
            // The workspace this window just asked for: show it.
            if (message.activate && expectSpawn.current) {
              expectSpawn.current = false;
              setPendingOpen(message.pane);
            }
            break;
          case "reply": {
            const resolve = pending.current.get(message.id);
            pending.current.delete(message.id);
            resolve?.(message.result);
            if (!resolve && "Err" in message.result) setNotice(message.result.Err);
            break;
          }
          case "error":
            setNotice(message.message);
            break;
        }
      },
      frame(frame) {
        if (frame.kind === OUTPUT) terms.get(frame.pane)?.frame(frame, false);
        else if (frame.kind === SNAPSHOT) terms.get(frame.pane)?.frame(frame, true);
      },
    });
    conn.current = connection;
    connection.open();

    function notify(id: PaneId, title: string, body: string) {
      const looking = id === view.current.focused && document.visibilityState === "visible";
      if (looking && document.hasFocus()) return;
      const native = desktopNotify();
      if (native) {
        // Refused when too many arrive at once; the tray count still has them.
        native({ pane: id, title: title || "perch", body }).catch(() => {});
        return;
      }
      if (notificationPermission() !== "granted") return;
      try {
        const n = new Notification(title || "perch", { body, tag: `perch-${id}` });
        n.onclick = () => {
          window.focus();
          n.close();
          window.dispatchEvent(new CustomEvent("perch-open", { detail: id }));
        };
      } catch {
        // Some mobile browsers only notify through a service worker.
      }
    }

    const onFocus = () => sendFocus();
    window.addEventListener("focus", onFocus);
    window.addEventListener("blur", onFocus);
    document.addEventListener("visibilitychange", onFocus);
    return () => {
      window.clearTimeout(timer);
      terms.onLayout = () => {};
      window.removeEventListener("focus", onFocus);
      window.removeEventListener("blur", onFocus);
      document.removeEventListener("visibilitychange", onFocus);
      connection.close();
      conn.current = null;
      for (const resolve of pending.current.values()) resolve({ Err: "disconnected" });
      pending.current.clear();
    };
  }, [name, terms, agentLogs, sendResize, sendFocus]);

  const openPane = useCallback(
    (pane: PaneId) => {
      const ws = workspaceOf(workspaces, pane);
      if (!ws) return;
      setWsId(ws.id);
      setFocusByWs((m) => new Map(m).set(ws.id, pane));
      setPhoneView("term");
      setDeskView("panes");
      pickedPane.current = pane;
      setPicked((n) => n + 1);
      // An explicit pick on a phone counts as having seen the ring.
      if (coarse && panes.get(pane)?.ring) conn.current?.send({ t: "ack_ring", pane, dismiss: true });
    },
    [workspaces, panes],
  );
  openPaneRef.current = openPane;

  // A search result: open its pane at the event.
  const jump = useCallback(
    (hit: SearchHit) => {
      if (hit.pane === null) return;
      const meta = panes.get(hit.pane);
      if (meta?.agent?.id === hit.agent) agentLogs.jump(hit.pane, hit.agent, hit.event);
      // An archived thread is in no workspace: bring it back first.
      if (meta?.agent?.id === hit.agent && meta.agent.archived) {
        void command({ op: "agent_thread", pane: hit.pane, agent: hit.agent, action: "restore" }).then((r) => {
          if ("Err" in r) setNotice(r.Err);
          else setPendingOpen(meta.id);
        });
      } else openPane(hit.pane);
    },
    [panes, agentLogs, openPane, command],
  );

  useEffect(() => {
    const open = (event: Event) => openPane((event as CustomEvent<PaneId>).detail);
    window.addEventListener("perch-open", open);
    return () => window.removeEventListener("perch-open", open);
  }, [openPane]);

  useEffect(() => {
    if (pendingOpen === null || !workspaceOf(workspaces, pendingOpen)) return;
    setPendingOpen(null);
    openPane(pendingOpen);
  }, [pendingOpen, workspaces, openPane]);

  // After the render that shows the picked pane, so it wins over a dialog
  // handing focus back. Phones don't, the keyboard would pop up.
  useEffect(() => {
    if (!picked || coarse) return;
    const frame = requestAnimationFrame(() => {
      const pane = pickedPane.current;
      if (pane !== null) terms.get(pane)?.focus();
    });
    return () => cancelAnimationFrame(frame);
  }, [picked, terms]);

  // The close dialog belongs to one workspace: when that one goes, so does it.
  useEffect(() => {
    if (dialog === "close-ws" && !workspaces.some((w) => w.id === closingWs)) setDialog(null);
  }, [dialog, workspaces, closingWs]);

  // Keep a valid workspace selected, else the first.
  useEffect(() => {
    if (wsId !== null && workspaces.some((w) => w.id === wsId)) return;
    const next = workspaces[0]?.id ?? null;
    if (next !== wsId) setWsId(next);
  }, [workspaces, wsId]);

  const live = status.kind === "live";

  // Presets for the palette; an older daemon doesn't know the request.
  useEffect(() => {
    if (!live) return;
    let stop = false;
    request({ op: "presets" }).then((result) => {
      if (stop) return;
      const body = "Ok" in result ? (result.Ok as Partial<Presets> & { ok?: boolean }) : null;
      setPresets(body?.ok && Array.isArray(body.presets) ? (body as Presets) : null);
    });
    return () => {
      stop = true;
    };
  }, [live, request, presetsRev]);

  // First run (#35): open the setup wizard once per browser, only on a
  // client that may change remote access, i.e. on this machine.
  useEffect(() => {
    if (!live || setupDone()) return;
    let stop = false;
    void request({ op: "remote_status" }).then((result) => {
      const body = "Ok" in result ? (result.Ok as { can_control?: boolean }) : null;
      if (!stop && body?.can_control && !setupDone()) setDialog((d) => d ?? "setup");
    });
    return () => {
      stop = true;
    };
  }, [live, request]);

  // Tell the daemon which pane this window looks at, and re-report sizes
  // when the workspace or the focus changes.
  useEffect(() => {
    if (!live || focused === null) return;
    sendFocus();
    terms.onLayout();
  }, [live, focused, wsId, phone, sendFocus, terms]);

  // A ring on the pane you are looking at is seen.
  const focusedRing = focused !== null ? panes.get(focused)?.ring?.kind : undefined;
  useEffect(() => {
    if (live && focused !== null && focusedRing && windowFocused()) {
      conn.current?.send({ t: "ack_ring", pane: focused });
    }
  }, [live, focused, focusedRing]);

  const projects = useMemo(() => buildTree(workspaces, panes, chatsDir), [workspaces, panes, chatsDir]);
  const items = useMemo(() => inboxItems(projects, dismissed), [projects, dismissed]);

  const panesRef = useRef(panes);
  panesRef.current = panes;
  const inboxActions: InboxActions = useMemo(
    () => ({
      request,
      // Through the control request, not as typed input: answering from the
      // inbox doesn't make this device the pane's size owner.
      keys: (pane, bytes) =>
        void request(
          bytes === "\r"
            ? { op: "send", pane, text: "", enter: true }
            : { op: "send", pane, text: bytes, enter: false },
        ),
      dismiss: (pane) => {
        const meta = panesRef.current.get(pane);
        if (meta) setDismissed((m) => new Map(m).set(pane, dismissal(meta)));
        conn.current?.send({ t: "ack_ring", pane, dismiss: true });
      },
      open: (pane) => window.dispatchEvent(new CustomEvent("perch-open", { detail: pane })),
      answer: (pane) => (pending, decision, suggestion, message, fullView) =>
        command({
          op: "agent_answer",
          pane,
          request_id: pending.request_id,
          tool_use_id: pending.tool_use_id ?? undefined,
          decision,
          suggestion,
          message,
          full_view: fullView || undefined,
        }),
      handoff: (pane, provider) => command({ op: "agent_handoff", pane, provider }),
      resume: (pane) => command({ op: "agent_resume", pane }),
    }),
    [request, command],
  );
  const approvals = useMemo(() => waitingWatcherItems(watchers), [watchers]);
  // Asked again after a memory notice changes and after Settings closes.
  const memoryNotices = [...panes.values()]
    .map((p) => (p.agent?.memory_notice ? `${p.agent.memory_notice.id}:${p.agent.memory_notice.state}` : ""))
    .join("");
  const memories = useMemoryCount(request, live && features.includes("rooms"), `${memoryNotices} ${dialog === "settings"}`);
  const inboxCount = items.length + approvals.length;
  const inbox = (
    <Inbox items={items} live={live} actions={inboxActions}>
      {approvals.map((approval) => (
        <WatcherApproval key={`${approval.item.id}-${approval.status}`} {...approval} live={live} request={request} open={inboxActions.open} />
      ))}
    </Inbox>
  );

  const now = useNow();
  const rows = useMemo(() => usageRows(usage, [...panes.values()], now), [usage, panes, now]);
  // Daemons that report usage say so; older ones get no pill.
  const usagePill = features.includes("usage") ? (
    <Usage
      rows={rows}
      live={live}
      open={usageOpen}
      onOpen={setUsageOpen}
      onReset={(provider, account, expect) => command({ op: "usage_reset", provider, account, expect })}
    />
  ) : null;

  const rings = [...panes.values()].filter((p) => p.ring).length;
  useEffect(() => {
    document.title = rings ? `(${rings}) perch` : "perch";
  }, [rings]);

  /** Open the home view with pane's ready brief; nothing is sent from here. */
  const continueIn = useCallback(
    (pane: PaneId) => {
      const meta = panesRef.current.get(pane);
      const next = meta ? continueDraft(meta) : null;
      if (!next) {
        setNotice("The handoff brief is not ready");
        return;
      }
      setDraft(next);
      setDeskView("home");
      setPhoneView("home");
    },
    [],
  );

  // A brief this window asked for opens as a draft once it is ready (without
  // focus, and never over another draft); one that failed or was cancelled
  // is forgotten.
  const draftFrom = draft?.from;
  useEffect(() => {
    for (const pane of [...askedBrief.current]) {
      const brief = panes.get(pane)?.agent?.brief;
      if (brief?.state === "ready") {
        askedBrief.current.delete(pane);
        if (draftFrom === undefined || draftFrom === pane) continueIn(pane);
        else setNotice("A handoff brief is ready: open it from its pane");
      } else if (!brief) askedBrief.current.delete(pane);
    }
  }, [panes, continueIn, draftFrom]);

  /** Settle, archive, restore or pin a thread (#32). A restored thread from
   * the archive opens once it is back in a workspace. */
  const thread = useCallback(
    async (meta: PaneMeta, action: ThreadAction) => {
      if (!meta.agent) return;
      const opens = action === "restore" && meta.agent.archived;
      const result = await command({ op: "agent_thread", pane: meta.id, agent: meta.agent.id, action });
      if ("Err" in result) setNotice(result.Err);
      else if (opens) setPendingOpen(meta.id);
    },
    [command],
  );
  const threads = features.includes("threads") ? thread : undefined;
  const archived = useMemo(() => archivedThreads(panes.values()), [panes]);
  const restore = useCallback((meta: PaneMeta) => void thread(meta, "restore"), [thread]);

  // The desktop app's environments; the name it gives this one wins over the
  // daemon's own.
  const envs = useEnvironments();
  const shownEnv = envs.list.find((e) => e.current)?.name;
  const machine = shownEnv ? environmentLabel(shownEnv) : env;

  const agents: AgentHost = useMemo(
    () => ({
      logs: agentLogs,
      live,
      files,
      subscribe: (id) =>
        conn.current?.send({ t: "agent_subscribe", panes: [{ id, ...agentLogs.cursor(id) }] }),
      unsubscribe: (id) => conn.current?.send({ t: "agent_unsubscribe", panes: [id] }),
      prompt: (pane, text) => command({ op: "agent_prompt", pane, text }),
      interrupt: (pane) => command({ op: "agent_interrupt", pane }),
      queue: (pane, action) => command({ op: "agent_queue", pane, ...action }),
      memory: (action) => request({ op: "memory", ...action }),
      trust: (pane) => command({ op: "trust_folder", pane }),
      handoff: (pane, provider) => command({ op: "agent_handoff", pane, provider }),
      resume: (pane) => command({ op: "agent_resume", pane }),
      setMode: async (pane, mode, confirmBypass) => {
        const result = await command({ op: "agent_set_mode", pane, mode, confirm_bypass: confirmBypass || undefined });
        return "Err" in result ? result.Err : null;
      },
      setModel: async (pane, choice) => {
        const result = await command({ op: "agent_set_model", pane, model: choice.model, effort: choice.effort });
        return "Err" in result ? result.Err : null;
      },
      brief: async (pane) => {
        const result = await command({ op: "agent_brief", pane });
        if (!("Err" in result)) askedBrief.current.add(pane);
        return result;
      },
      continueIn,
      paneOf: (agent) => [...panesRef.current.values()].find((p) => p.agent?.id === agent)?.id ?? null,
      // A linked thread may be archived: restoring it opens it.
      openPane: (pane) => {
        const meta = panesRef.current.get(pane);
        if (meta?.agent?.archived) restore(meta);
        else openPane(pane);
      },
      thread: threads,
      fork: features.includes("thread_forks") ? async (pane, agent, event, replacement) => {
        const result = await command({ op: "agent_fork", pane, agent, event, replacement });
        if ("Ok" in result && typeof result.Ok === "number") setPendingOpen(result.Ok);
        return result;
      } : undefined,
      chatMove: features.includes("chats") && chatsDir ? (meta) => setMovingChat(meta.id) : undefined,
      chatsDir,
      room: features.includes("rooms")
        ? {
            profiles: async () => {
              const result = await request({ op: "profiles" });
              return "Ok" in result ? profilesOf(result.Ok) : [];
            },
            say: async (thread, handles, text) => {
              const result = await request({ op: "room_say", thread, handles, text });
              if ("Err" in result) return result.Err;
              const reply = result.Ok as { ok?: boolean; error?: string } | null;
              return reply?.ok ? null : (reply?.error ?? "not sent");
            },
            members: (thread) => [...panesRef.current.values()].filter((p) => p.parent === thread && p.agent?.profile),
          }
        : undefined,
      ports: async (pane) => {
        const result = await request({ op: "pane_ports", pane });
        return "Ok" in result ? parsePorts(result.Ok) : null;
      },
      commands: features.includes("composer")
        ? async (pane) => {
            const result = await request({ op: "agent_commands", pane });
            return "Ok" in result ? commandsOf(result.Ok) : null;
          }
        : undefined,
      findFiles: features.includes("composer")
        ? async (pane, query) => {
            const result = await request({ op: "agent_files", pane, query });
            return "Ok" in result ? filesOf(result.Ok) : null;
          }
        : undefined,
      machine,
    }),
    [agentLogs, live, files, command, request, continueIn, openPane, threads, restore, features, machine],
  );

  const host: PaneHost = useMemo(
    () => ({
      terms,
      events,
      live,
      fontSize: Math.round((phone ? 12 : 13) * prefs.zoom),
      subscribe: (id) => conn.current?.send({ t: "subscribe", panes: [{ id }] }),
      unsubscribe: (id) => conn.current?.send({ t: "unsubscribe", panes: [id] }),
      agents,
      permissions: {
        render: (meta: PaneMeta, requestId: string) => {
          const pending = meta.agent?.pending.find((p) => p.request_id === requestId);
          return pending ? (
            // The chat card shows the whole input from the event.
            <PermissionAnswer pending={pending} live={live} answer={inboxActions.answer(meta.id)} fullView />
          ) : null;
        },
      },
    }),
    [terms, events, live, phone, prefs.zoom, agents, inboxActions],
  );

  function focusPane(pane: PaneId) {
    if (wsId === null) return;
    setFocusByWs((m) => (m.get(wsId) === pane ? m : new Map(m).set(wsId, pane)));
  }

  async function setRatio(path: string, ratio: number) {
    if (!workspace) return;
    const result = await command({ op: "set_ratio", ws: workspace.id, path, ratio });
    if ("Err" in result) setNotice(result.Err);
  }

  function pressKey(key: Key) {
    const term = focused !== null ? terms.get(focused) : undefined;
    if (!term) return;
    const bytes = keyBytes(key, ctrl, (dir, withCtrl) => term.arrow(dir, withCtrl));
    setCtrl(false);
    conn.current?.sendBinary(inputFrame(term.pane, bytes));
  }

  /** The size a new workspace gets: the layout box in cells. */
  function newArea() {
    const box = layoutBox.current?.getBoundingClientRect();
    const term = terms.all().find((t) => t.host.clientWidth > 0);
    const dims = term?.proposed();
    const fontSize = host.fontSize;
    const cellW = term && dims ? term.host.clientWidth / dims.cols : fontSize * 0.6;
    const cellH = term && dims ? term.host.clientHeight / dims.rows : fontSize * 1.2;
    if (!box || box.width === 0) return { width: 100, height: 30 };
    return {
      width: Math.max(20, Math.floor(box.width / cellW)),
      height: Math.max(10, Math.floor(box.height / cellH)),
    };
  }

  async function newWorkspace(preset: string) {
    expectSpawn.current = true;
    const result = await command({ op: "new_workspace", preset, cwd_from: focused, area: newArea() });
    if ("Err" in result) {
      expectSpawn.current = false;
      setNotice(result.Err);
    }
  }

  /** A workspace in a new worktree of the focused pane's repository. */
  async function newWorktree(preset: string, spec: WorktreeSpec): Promise<string | null> {
    expectSpawn.current = true;
    const result = await command({ op: "new_workspace", preset, cwd_from: focused, area: newArea(), worktree: spec });
    if ("Err" in result) {
      expectSpawn.current = false;
      return result.Err;
    }
    return null;
  }

  /** Close workspace `ws` (the dialog's, not whichever is selected now). */
  async function closeWorkspace(ws: number, remove: boolean, force: boolean): Promise<CloseRefusal | null> {
    const result = await command({ op: "close_workspace", ws, remove_worktree: remove, force });
    if ("Err" in result) return { error: result.Err, workLoss: false };
    // A work-loss refusal is an Ok reply with a flag, so it can be forced.
    const body = result.Ok as { ok?: boolean; error?: string; refusal?: string } | null;
    if (body && body.ok === false) {
      return { error: body.error ?? "refused", workLoss: body.refusal === "work_loss" };
    }
    return null;
  }

  function openNewWorktree() {
    setRepoTrusted(null);
    setDialog("worktree");
    if (focused === null) return;
    void request({ op: "worktree_info", pane: focused }).then((result) => {
      const body = "Ok" in result ? (result.Ok as WorktreeInfo) : null;
      setRepoTrusted(body?.ok ? !!body.trusted : null);
    });
  }

  async function newAgent(provider: "claude" | "codex") {
    expectSpawn.current = true;
    const result = await command({ op: "new_agent", provider, cwd_from: focused, area: newArea() });
    if ("Err" in result) {
      expectSpawn.current = false;
      setNotice(result.Err);
    }
  }

  /** Home's Send: an agent pane in the chosen folder with the first prompt,
   * or the thread continued from a brief (#57). */
  async function startFromHome(start: HomeStart): Promise<string | null> {
    expectSpawn.current = true;
    const result = await command({
      op: "new_agent",
      provider: start.provider,
      cwd: start.cwd ?? undefined,
      // No folder (#111): the daemon makes an empty chat folder.
      chat: start.chat ? {} : undefined,
      cwd_from: null,
      prompt: start.prompt,
      area: newArea(),
      permission_mode: start.mode ?? undefined,
      confirm_bypass: start.mode === "bypassPermissions" || undefined,
      model: start.model ?? undefined,
      effort: start.effort ?? undefined,
      continue_from: start.continueFrom,
    });
    if ("Err" in result) {
      expectSpawn.current = false;
      return result.Err;
    }
    if (start.continueFrom !== undefined) setDraft(null);
    setDeskView("panes");
    if (phone) setPhoneView("term");
    return null;
  }

  function show(next: DeskView) {
    setDeskView(next);
    if (phone) setPhoneView(next === "panes" ? "term" : next);
  }

  /** The watchers view: one item's detail, or all of them. */
  function showWatchers(selection: WatchSelection | null) {
    setWatching(selection);
    show("watchers");
  }

  function newWatch(kind: WatcherCreate) {
    showWatchers(null);
    if (watchers) setNewWatcher(kind);
    else setNewSchedule(true);
  }

  /** A room starts with a mention in a thread: the focused one, if it is one. */
  async function newRoom() {
    const meta = focused === null ? undefined : panesRef.current.get(focused);
    const thread = meta?.agent && !meta.agent.profile && !meta.agent.settled ? meta : undefined;
    if (!thread) {
      show("home");
      setNotice("A room starts in a thread: open or start one, then press + on Rooms or type @name on a new line");
      return;
    }
    const result = await request({ op: "profiles" });
    if ("Err" in result) return setNotice(result.Err);
    if (!profilesOf(result.Ok).length) {
      setNotice("No agent profiles yet: add one to bring it into a room");
      return;
    }
    openPane(thread.id);
    askMention(thread.id);
  }

  function askToCloseWorkspace() {
    if (!workspace) return;
    setClosingWs(workspace.id);
    setDialog("close-ws");
  }

  /** The sidebar's agent threads in order, for Alt+Up / Alt+Down. */
  function threadOrder(): PaneId[] {
    return projects.flatMap((p) => p.workspaces.flatMap((w) => w.agents.map((a) => a.pane.id)));
  }

  /** Clicks a control of the visible view marked with `data-k`. */
  function keyTarget(name: string): HTMLElement | null {
    const all = [...document.querySelectorAll<HTMLElement>(`[data-k="${name}"]`)];
    return all.find((el) => el.offsetParent !== null && !el.closest("[hidden]")) ?? null;
  }

  function closeView() {
    const onThread = phone ? phoneView === "term" : deskView === "panes";
    if (onThread) {
      if (focused !== null) setClosed((list) => [...list.filter((id) => id !== focused), focused].slice(-20));
      show("home");
    } else if (deskView !== "home") show("panes");
  }

  function reopenView() {
    const alive = closed.filter((id) => panesRef.current.has(id));
    const last = alive[alive.length - 1];
    setClosed(alive.slice(0, -1));
    if (last !== undefined) openPane(last);
  }

  async function splitHere() {
    if (focused === null || !live) return;
    const area = newArea();
    expectSpawn.current = true;
    const result = await command({
      op: "split",
      pane: focused,
      preset: defaultPreset,
      split: "Horizontal",
      rows: area.height,
      cols: Math.max(20, Math.floor(area.width / 2)),
    });
    if ("Err" in result) {
      expectSpawn.current = false;
      setNotice(result.Err);
    }
  }

  /** Close every pane in the chat's folder, move it, start a thread there. */
  async function moveChat(meta: PaneMeta, dest: string): Promise<string | null> {
    const from = meta.cwd;
    if (!from) return "This chat has no folder";
    // Check first: a refused move must not stop the chat's agent.
    const checked = await request({ op: "chat_to_workspace", path: from, dest, check: true });
    if ("Err" in checked) return checked.Err;
    const ok = checked.Ok as { ok?: boolean; error?: string };
    if (!ok.ok) return ok.error ?? "The chat can't move there";
    const inside = (cwd: string | null) => !!cwd && (cwd === from || cwd.startsWith(`${from}/`));
    for (const pane of [...panesRef.current.values()].filter((p) => inside(p.cwd))) {
      const closed = await command({ op: "close", pane: pane.id });
      if ("Err" in closed) return closed.Err;
    }
    const moved = await request({ op: "chat_to_workspace", path: from, dest });
    if ("Err" in moved) return moved.Err;
    const reply = moved.Ok as { ok?: boolean; path?: string; error?: string };
    if (!reply.ok || !reply.path) return reply.error ?? "The chat was not moved";
    setMovingChat(null);
    const provider = meta.agent?.provider === "codex" ? "codex" : "claude";
    expectSpawn.current = true;
    const started = await command({ op: "new_agent", provider, cwd: reply.path, cwd_from: null, area: newArea() });
    if ("Err" in started) {
      expectSpawn.current = false;
      setNotice(`Moved to ${reply.path}, but no thread started there: ${started.Err}`);
    } else setNotice(`Moved the chat to ${reply.path}`);
    return null;
  }

  function runKey(hit: Hit, fromPalette = false) {
    const blocked = movingChat !== null || (!fromPalette && (dialog !== null || typeof usageOpen === "object"));
    switch (hit.action) {
      case "palette":
        if (movingChat !== null) return;
        if (dialog === null || dialog === "palette") setDialog((d) => (d === "palette" ? null : "palette"));
        return;
      case "settings": {
        const usageConfirm = typeof usageOpen === "object";
        const otherModal = document.querySelector('[aria-modal="true"]:not(.palette)') !== null;
        if (!canOpenSettings({ dialog, usageConfirm, otherModal })) return;
        setUsageOpen(false);
        setSettingsAt(null);
        setDialog("settings");
        return;
      }
      case "shortcuts":
        if (movingChat !== null) return;
        if (dialog === "shortcuts") setDialog(null);
        else if (fromPalette || dialog === null || dialog === "palette") setDialog("shortcuts");
        return;
    }
    if (blocked) return;
    switch (hit.action) {
      case "new-task":
      case "new-chat":
        // Leaving a thread this way can be undone with reopen, like close.
        if ((phone ? phoneView === "term" : deskView === "panes") && focused !== null) {
          setClosed((list) => [...list.filter((id) => id !== focused), focused].slice(-20));
        }
        show("home");
        setHomeKey({ chat: hit.action === "new-chat" });
        return;
      case "toggle-sidebar":
        setSideHidden((h) => !h);
        return;
      case "overview":
        show("overview");
        return;
      case "inbox":
        show("inbox");
        return;
      case "search":
        show("search");
        return;
      case "next-needs-you": {
        const next = stepThread(items.map((i) => i.pane.id), focused, 1);
        if (next !== null) openPane(next);
        else setNotice("No agent needs you right now");
        return;
      }
      case "prev-thread":
      case "next-thread": {
        const next = stepThread(threadOrder(), focused, hit.action === "next-thread" ? 1 : -1);
        if (next !== null) openPane(next);
        return;
      }
      case "workspace": {
        const ws = workspaces[(hit.index ?? 1) - 1];
        if (!ws) return;
        setWsId(ws.id);
        show("panes");
        return;
      }
      case "focus-composer":
        keyTarget("composer")?.focus();
        return;
      case "model-picker":
        keyTarget("model")?.click();
        return;
      case "diff":
        if (canDiff) {
          show("panes");
          setDiffOpen(true);
        }
        return;
      case "find":
        setFindOpen(true);
        return;
      case "split":
        void splitHere();
        return;
      case "close":
        if (findOpen) setFindOpen(false);
        else closeView();
        return;
      case "reopen":
        reopenView();
        return;
    }
  }

  useShortcuts({
    bindings,
    desktop: (event) => {
      if (!window.__PERCH_DESKTOP__?.environments || !event.ctrlKey || event.metaKey ||
          event.getModifierState("AltGraph") || event.isComposing) return false;
      const key = event.key.toLowerCase();
      if (key !== "tab" && (event.shiftKey || key !== "t")) return false;
      // The terminal keeps Ctrl+T (#111); Ctrl+Tab is never a terminal key.
      if (key === "t" && document.activeElement?.closest(".xterm")) return false;
      if (event.repeat || dialog || usageOpen || !live || document.querySelector('[aria-modal="true"]')) {
        return true;
      }
      if (key === "t") show("home");
      else if (workspaces.length) {
        const direction = event.shiftKey ? -1 : 1;
        const index = workspaces.findIndex((ws) => ws.id === wsId);
        const next = index < 0
          ? (event.shiftKey ? workspaces.length - 1 : 0)
          : (index + direction + workspaces.length) % workspaces.length;
        setWsId(workspaces[next].id);
        show("panes");
      }
      return true;
    },
    action: (hit) => runKey(hit),
    zoom: prefs.zoomBy,
    zoomReset: prefs.zoomReset,
  });

  async function enableNotifications() {
    try {
      setPermission(await Notification.requestPermission());
    } catch {
      setPermission(notificationPermission());
    }
  }


  useTray({
    env: machine,
    live,
    items,
    panes,
    rows,
    schedules,
    request,
    time: resetTime,
    run: (action) => {
      switch (action.kind) {
        case "open":
          if (panes.has(action.pane)) openPane(action.pane);
          break;
        case "inbox":
          show("inbox");
          break;
        case "new-task":
          show("home");
          break;
        case "pause-all":
          // A misclick in a menu must not cost every running turn.
          setDialog("pause-all");
          break;
        case "reset":
          // The confirm in the window: the tray never spends one itself.
          setUsageOpen({ confirm: action.account });
          break;
        case "settings":
          setSettingsAt("tray");
          setDialog("settings");
          break;
      }
    },
  });

  // The selected git workspace's PR and checks, every two minutes (#83).
  const prWs = features.includes("diff") && status.kind === "live" && workspace ? workspace.id : null;
  useEffect(() => {
    if (prWs === null) return;
    let gone = false;
    const poll = async () => {
      const r = await request({ op: "workspace_pr", ws: prWs });
      if (gone || "Err" in r) return;
      const a = r.Ok as { ok?: boolean; pr?: PrInfo | null };
      if (a.ok) notePr(prWs, a.pr && safeUrl(a.pr.url) ? a.pr : null);
    };
    void poll();
    const t = window.setInterval(() => void poll(), 120_000);
    return () => {
      gone = true;
      window.clearInterval(t);
    };
  }, [prWs, request, notePr]);

  if (status.kind === "unpaired") return <PairForm onPaired={onPaired} />;
  if (status.kind === "failed") return <Refused reason={status.reason} onRetry={onRetry} />;

  const current = focused !== null ? panes.get(focused) : undefined;
  /** The diff panel (#41) is for git workspaces. */
  const canDiff = features.includes("diff") && !!workspace && !!(workspace.worktree || current?.project);
  const wsLabel = projects.flatMap((p) => p.workspaces).find((w) => w.ws.id === wsId)?.label;

  const defaultPreset = presets?.default ?? "shell";
  const kb = (action: Action) => shortcutLabel(action, keyHost, keyMac, bindings);
  /** Keymap commands the palette has no other entry for (#111). */
  const keyItems: PaletteItem[] = [
    { id: "key-new-task", icon: "plus", group: "New", label: "New task", hint: "pick a folder or No folder", keys: kb("new-task"), opens: true, run: () => runKey(hitFor("new-task"), true) },
    { id: "key-new-chat", icon: "chat", group: "New", label: "New chat with no folder", keys: kb("new-chat"), opens: true, run: () => runKey(hitFor("new-chat"), true) },
    { id: "key-next-needs", icon: "inbox", group: "View", label: "Next agent that needs you", keys: kb("next-needs-you"), opens: true, run: () => runKey(hitFor("next-needs-you"), true) },
    { id: "key-prev-thread", icon: "arrowUp", group: "View", label: "Previous thread", keys: kb("prev-thread"), opens: true, run: () => runKey(hitFor("prev-thread"), true) },
    { id: "key-next-thread", icon: "chevDown", group: "View", label: "Next thread", keys: kb("next-thread"), opens: true, run: () => runKey(hitFor("next-thread"), true) },
    { id: "key-sidebar", icon: "split", group: "View", label: sideHidden ? "Show sidebar" : "Hide sidebar", keys: kb("toggle-sidebar"), run: () => runKey(hitFor("toggle-sidebar"), true) },
    { id: "key-composer", icon: "chat", group: "View", label: "Focus the composer", keys: kb("focus-composer"), opens: true, run: () => runKey(hitFor("focus-composer"), true) },
    { id: "key-model", icon: "sliders", group: "Workspace", label: "Model and effort", keys: kb("model-picker"), opens: true, run: () => runKey(hitFor("model-picker"), true) },
    { id: "key-find", icon: "eye", group: "View", label: "Find in the thread", keys: kb("find"), opens: true, run: () => runKey(hitFor("find"), true) },
    { id: "key-split", icon: "split", group: "Workspace", label: "Split: new pane next to this one", hint: defaultPreset, keys: kb("split"), opens: true, run: () => runKey(hitFor("split"), true) },
    { id: "key-close", icon: "x", group: "View", label: "Close the view", hint: "the agent keeps running", keys: kb("close"), opens: true, run: () => runKey(hitFor("close"), true) },
    { id: "key-reopen", icon: "refresh", group: "View", label: "Reopen the last closed view", keys: kb("reopen"), opens: true, run: () => runKey(hitFor("reopen"), true) },
    { id: "key-shortcuts", icon: "keyboard", group: "Settings", label: "Keyboard shortcuts", keys: kb("shortcuts"), opens: true, run: () => runKey(hitFor("shortcuts"), true) },
    ...workspaces.slice(0, 9).map((ws, i) => ({
      id: `key-ws-${ws.id}`,
      icon: "folder" as const,
      group: "Workspaces",
      label: `Go to ${visible(projects.flatMap((p) => p.workspaces).find((w) => w.ws.id === ws.id)?.label ?? `workspace ${i + 1}`)}`,
      keys: kb("workspace").replace("1..9", String(i + 1)),
      opens: true,
      run: () => runKey(hitFor("workspace", i + 1), true),
    })),
  ];
  const paletteItems: PaletteItem[] = [
    {
      id: "new", icon: "plus" as const,
      group: "New",
      label: "New workspace",
      hint: defaultPreset,
      opens: true,
      run: () => void newWorkspace(defaultPreset),
    },
    {
      id: "new-agent", icon: "claude" as const,
      group: "New",
      label: "New Claude agent",
      hint: "chat with tool approvals",
      opens: true,
      run: () => void newAgent("claude"),
    },
    {
      id: "new-codex-agent", icon: "codex" as const,
      group: "New",
      label: "New Codex agent",
      hint: "codex app-server, chat with approvals",
      opens: true,
      run: () => void newAgent("codex"),
    },
    ...(canDiff
      ? [
          {
            id: "diff", icon: "branch" as const,
            group: "Workspace",
            label: diffOpen ? "Close diff" : "Open diff",
            hint: "changes, stage or revert hunks, comment",
            keys: kb("diff"),
            run: () => {
              show("panes");
              setDiffOpen(!diffOpen);
            },
          },
        ]
      : []),
    ...(features.includes("worktrees") && current?.project
      ? [
          {
            id: "new-worktree", icon: "branch" as const,
            group: "New",
            label: "New worktree workspace",
            hint: `branch of ${current.project.split("/").pop()}`,
            opens: true,
            run: openNewWorktree,
          },
        ]
      : []),
    ...(current?.agent && threads
      ? threadChoices(current.agent)
          .filter((c) => !c.disabled)
          .map((c) => ({
            id: `thread-${c.action}`,
            icon: (c.action === "archive" ? "archive" : c.action === "pin" || c.action === "unpin" ? "pin" : "check") as IconName,
            group: "Agent",
            label: c.label,
            hint: c.note,
            run: () => void threads(current, c.action),
          }))
      : []),
    ...(current?.agent && !current.agent.limit && !current.agent.settled
      ? [
          current.agent.brief?.state === "ready"
            ? {
                id: "continue", icon: "arrowUp" as const,
                group: "Agent",
                label: "Continue in new thread",
                hint: "open the handoff brief as a draft",
                opens: true,
                run: () => continueIn(current.id),
              }
            : {
                id: "continue", icon: "arrowUp" as const,
                group: "Agent",
                label: "Continue in new thread",
                hint: current.agent.brief ? "the handoff brief is on its way" : "asks the agent for a handoff brief first",
                run: () => {
                  if (!current.agent?.brief) void agents.brief(current.id).then((r) => "Err" in r && setNotice(r.Err));
                },
              },
        ]
      : []),
    ...(workspace
      ? [
          {
            id: "close-ws", icon: "x" as const,
            group: "Workspace",
            label: workspace.worktree ? "Close workspace and worktree" : "Close workspace",
            hint: workspace.worktree ? `keep or remove ${workspace.worktree.branch}` : wsLabel,
            opens: true,
            run: askToCloseWorkspace,
          },
        ]
      : []),
    ...(presets?.presets ?? [])
      .filter((p) => p.name !== defaultPreset)
      .map((p) => ({
        id: `preset-${p.name}`, icon: "term" as const,
        group: "New",
        label: `New workspace with ${p.name}`,
        hint: p.command.join(" ") || "shell",
        opens: true,
        run: () => void newWorkspace(p.name),
      })),
    ...projects.flatMap((project) =>
      project.workspaces.flatMap((w) =>
        w.agents.map(({ pane }) => ({
          id: `pane-${pane.id}`,
          group: "Agents",
          pane,
          label: visible(pane.title),
          hint: `${visible(w.label)} · ${activityLabel[activity(pane)]}`,
          opens: true,
          run: () => openPane(pane.id),
        })),
      ),
    ),
    { id: "overview", icon: "grid" as const, group: "View", label: "Overview", hint: "all agents", keys: kb("overview"), run: () => show("overview") },
    {
      id: "watchers", icon: "clock" as const,
      group: "View",
      label: "Watchers",
      hint: schedules ? `${(watchers?.length ?? 0) + schedules.length} watching` : "",
      run: () => showWatchers(null),
    },
    ...(schedules
      ? [
          {
            id: "new-schedule", icon: "plus" as const,
            group: "Schedules",
            label: "New schedule",
            hint: "an agent on a cron schedule",
            run: () => {
              showWatchers(null);
              setNewSchedule(true);
            },
          },
          ...schedules.map((s) => ({
            id: `run-schedule-${s.id}`, icon: "bolt" as const,
            group: "Schedules",
            label: `Run ${s.name} now`,
            hint: s.cron,
            run: () => void scheduleActions.runNow(s.id, s.rev).then((e) => e && setNotice(e)),
          })),
        ]
      : []),
    { id: "inbox", icon: "inbox" as const, group: "View", label: "Inbox", hint: `${inboxCount} waiting`, keys: kb("inbox"), run: () => show("inbox") },
    { id: "panes", icon: "split" as const, group: "View", label: "Terminals", run: () => show("panes") },
    {
      id: "search", icon: "search" as const,
      group: "View",
      label: "Search history",
      hint: "prompts, replies, tool calls",
      keys: kb("search"),
      run: () => show("search"),
    },
    { id: "settings", icon: "sliders" as const, group: "Settings", label: "Settings", keys: kb("settings"), opens: true, run: () => setDialog("settings") },
    { id: "memory", icon: "book" as const, group: "Settings", label: "Memory", opens: true, run: () => {
      setSettingsAt("memory");
      setDialog("settings");
    } },
    {
      id: "setup", icon: "sliders" as const,
      group: "Settings",
      label: "Set up perch",
      hint: "accounts, remote, notifications",
      opens: true,
      run: () => {
        setSetupAt("Agent accounts");
        setDialog("setup");
      },
    },
    {
      id: "remote-setup", icon: "globe" as const,
      group: "Settings",
      label: "Set up remote access",
      hint: "pair a phone",
      opens: true,
      run: () => {
        setSetupAt("Remote access");
        setDialog("setup");
      },
    },
    {
      id: "density", icon: "sliders" as const,
      group: "Settings",
      label: prefs.density === "compact" ? "Comfortable rows" : "Compact rows",
      run: () => prefs.setDensity(prefs.density === "compact" ? "comfortable" : "compact"),
    },
    { id: "zoom-in", icon: "plus" as const, group: "Settings", label: "Zoom in", hint: "Ctrl+=", run: () => prefs.zoomBy(1) },
    { id: "zoom-out", icon: "minus" as const, group: "Settings", label: "Zoom out", hint: "Ctrl+-", run: () => prefs.zoomBy(-1) },
    { id: "zoom-reset", icon: "frame" as const, group: "Settings", label: "Reset zoom", hint: "Ctrl+0", run: prefs.zoomReset },
    ...keyItems,
  ];

  const dialogs = (
    <>
      {dialog === "palette" && <Palette items={paletteItems} onClose={() => setDialog(null)} />}
      {dialog === "shortcuts" && (
        <KeysOverlay
          host={keyHost}
          mac={keyMac}
          bindings={bindings}
          onEdit={() => {
            setSettingsAt("shortcuts");
            setDialog("settings");
          }}
          onClose={() => setDialog(null)}
        />
      )}
      {movingChat !== null && chatsDir && (() => {
        const meta = panes.get(movingChat);
        if (!meta?.cwd) return null;
        return (
          <ChatMove
            cwd={meta.cwd}
            chatsDir={chatsDir}
            live={live}
            onClose={() => setMovingChat(null)}
            onMove={(dest) => moveChat(meta, dest)}
          />
        );
      })()}
      {dialog === "worktree" && current?.project && (
        <NewWorktree
          repo={current.project}
          presets={presets?.presets ?? []}
          defaultPreset={defaultPreset}
          trusted={repoTrusted}
          onCreate={newWorktree}
          onClose={() => setDialog(null)}
        />
      )}
      {dialog === "close-ws" && closingWs !== null && (() => {
        const ws = workspaces.find((w) => w.id === closingWs);
        if (!ws) return null;
        const label = projects.flatMap((p) => p.workspaces).find((w) => w.ws.id === ws.id)?.label;
        return (
          <CloseWorkspace
            key={ws.id}
            ws={ws}
            label={label ?? "workspace"}
            onCloseWorkspace={(remove, force) => closeWorkspace(ws.id, remove, force)}
            onClose={() => setDialog(null)}
          />
        );
      })()}
      {dialog === "pause-all" && (
        <PauseAll
          busy={[...panes.values()].filter((p) => p.agent?.busy).map((p) => p.id)}
          live={live}
          onPause={(ids) => {
            for (const pane of ids) void command({ op: "agent_interrupt", pane });
          }}
          onClose={() => setDialog(null)}
        />
      )}
      {dialog === "dictation" && (
        <Dialog label="Install dictation" onClose={() => setDialog(null)} className="settings wt-dialog">
          <div onKeyDown={(e) => e.key === "Escape" && setDialog(null)}>
            <h2>Install dictation on {env}</h2>
            <DictationInstall request={request} live={live} />
            <div className="dialog-actions">
              <button type="button" className="button quiet" autoFocus onClick={() => setDialog(null)}>
                Close
              </button>
            </div>
          </div>
        </Dialog>
      )}
      {dialog === "setup" && (
        <SetupWizard
          request={request}
          live={live}
          env={env}
          presets={presets}
          start={setupAt}
          onSignIn={async (target) => {
            expectSpawn.current = true;
            const result = await command({ op: "setup_sign_in", target, area: newArea() });
            if ("Err" in result) {
              expectSpawn.current = false;
              return result.Err;
            }
            setSetupAt(target === "tailscale" ? "Remote access" : "Agent accounts");
            setDialog(null);
            setNotice("Finish signing in in the new terminal, then open Set up perch again from Ctrl+K.");
            return null;
          }}
          onDefaults={() => setPresetsRev((n) => n + 1)}
          onStep={setSetupAt}
          onClose={() => setDialog(null)}
        />
      )}
      {dialog === "settings" && (
        <Settings
          prefs={prefs}
          keyHost={keyHost}
          keyMac={keyMac}
          bindings={bindings}
          request={request}
          live={live}
          env={env}
          notifications={permission}
          onNotifications={enableNotifications}
          section={settingsAt}
          onSignIn={async (target) => {
            expectSpawn.current = true;
            const result = await command({ op: "setup_sign_in", target, area: newArea() });
            if ("Err" in result) {
              expectSpawn.current = false;
              return result.Err;
            }
            setSettingsAt("providers");
            setDialog(null);
            setNotice("Finish signing in in the new terminal, then check again in Settings, Providers.");
            return null;
          }}
          onSetup={(step) => {
            setSettingsAt(null);
            setSetupAt(step ?? "Agent accounts");
            setDialog("setup");
          }}
          memorySourceTitle={(agent) => [...panes.values()].find((p) => p.agent?.id === agent)?.title}
          openMemorySource={(agent, event) => {
            const meta = [...panes.values()].find((p) => p.agent?.id === agent);
            if (!meta) return;
            agentLogs.jump(meta.id, agent, event);
            setDialog(null);
            setSettingsAt(null);
            if (meta.agent?.archived) restore(meta);
            else openPane(meta.id);
          }}
          onClose={() => {
            setSettingsAt(null);
            setDialog(null);
          }}
        />
      )}
    </>
  );
  const overview = <Overview projects={projects} live={live} actions={inboxActions} />;
  // A detail whose watcher or schedule is gone falls back to the list.
  const detail = watching &&
    (watching.kind === "watcher" ? watchers : schedules)?.some((item) => item.id === watching.id)
    ? watching : null;
  // Both stay mounted across details, so open forms and a new secret stay.
  const watcherList = watchers && (
    <Watchers watchers={watchers} presets={(presets?.presets ?? [])
      .filter((p) => p.agent && !["bypass", "bypassPermissions", "danger-full-access"].includes(p.permission_mode ?? ""))
      .map((p) => p.name)}
      live={live} request={request} open={inboxActions.open}
      only={detail ? (detail.kind === "watcher" ? detail.id : null) : undefined}
      create={newWatcher} onCreated={() => setNewWatcher(null)} />
  );
  const watchersView = (
    <>
      {detail && (
        <div className="watch-back">
          <button type="button" className="button quiet" onClick={() => setWatching(null)}>
            <Icon name="back" />
            All watchers
          </button>
          {detail.kind === "watcher" && approvals.some((a) => a.watcher.id === detail.id) && (
            <button type="button" className="button" onClick={() => show("inbox")}>
              Answer in Inbox
            </button>
          )}
        </div>
      )}
      <Schedules
        schedules={schedules}
        presets={(presets?.presets ?? []).filter((p) => p.agent).map((p) => p.name)}
        modes={Object.fromEntries((presets?.presets ?? []).map((p) => [p.name, p.permission_mode ?? null]))}
        live={live}
        actions={scheduleActions}
        create={newSchedule}
        onCreated={() => setNewSchedule(false)}
        only={detail ? (detail.kind === "schedule" ? detail.id : null) : undefined}
      >
        {watcherList}
      </Schedules>
    </>
  );
  const diffPanel = (ws: number) => (
    <DiffPanel ws={ws} live={live} request={request} onClose={() => setDiffOpen(false)} onPr={notePr} />
  );
  const search = <SearchView projects={projects} live={live} request={request} onJump={jump} />;

  const banners = (
    <>
      {status.kind !== "live" && (
        <div className="banner">
          <StatusLine status={status} />
        </div>
      )}
      {notice && (
        <div className="banner error" onClick={() => setNotice(null)}>
          {notice}
        </div>
      )}
    </>
  );
  const notify = permission === "default" && (
    <button type="button" className="link" onClick={enableNotifications}>
      Enable notifications
    </button>
  );
  const sidebar: SidebarProps = {
    env: machine,
    machines: envs.list.length ? <Machines envs={envs} live={status.kind === "live"} /> : undefined,
    live: status.kind === "live",
    projects,
    items,
    approvals: approvals.map(({ watcher, item, status }) => ({
      key: `${item.id}-${status}`,
      name: watcher.name,
      title: item.title,
    })),
    view: deskView,
    selectedWs: wsId,
    focused,
    onWorkspace: (id) => {
      setWsId(id);
      show("panes");
    },
    onPane: (_, pane) => openPane(pane),
    archived,
    onRestore: restore,
    onView: (view) => (view === "watchers" ? showWatchers(null) : show(view)),
    onSearch: () => setDialog("palette"),
    onNewTask: () => show("home"),
    memories,
    onMemory: () => {
      setSettingsAt("memory");
      setDialog("settings");
    },
    rooms: features.includes("rooms") ? roomRows(projects, activity, moreUrgent) : null,
    onNewRoom: () => void newRoom(),
    watch: watchers || schedules
      ? {
          rows: watchRows(watchers, schedules, now * 1000),
          selected: detail,
          onOpen: (row) => showWatchers({ kind: row.kind, id: row.id }),
          onNew: () => newWatch("form"),
          onDescribe: watchers ? () => newWatch("describe") : undefined,
        }
      : null,
    onSettings: () => setDialog("settings"),
    clients: status.kind === "live" ? clients : null,
    footer: notify,
    prs,
  };

  const openDictation = () => setDialog("dictation");

  if (phone) {
    return (
      <DictationEnv.Provider value={env}>
        <DictationOffer.Provider value={openDictation}>
        <Phone
          view={phoneView}
          onView={setPhoneView}
          env={machine}
          // The tabs change the phone's view on their own, so no row in the
          // sidebar counts as already open.
          sidebar={
            <Sidebar {...sidebar} view="panes" onView={(view) => (view === "watchers" ? showWatchers(null) : show(view))}
              footer={<>{notify}{status.kind !== "live" && <StatusLine status={status} />}</>} />
          }
          inboxCount={inboxCount}
          wsId={wsId}
          focused={focused}
          current={current}
          wsLabel={wsLabel}
          host={host}
          ctrl={ctrl}
          onCtrl={setCtrl}
          onKey={pressKey}
          onOpen={openPane}
          home={
            <Home
              key={draft?.from ?? "new"}
              projects={projects}
              env={env}
              draft={draft}
              onDiscard={() => setDraft(null)}
              onStart={startFromHome}
              onOpen={(_, pane) => openPane(pane)}
              pickFolder={homeKey}
                onPickDone={() => setHomeKey(null)}
                noFolder={features.includes("chats")}
            />
          }
          inbox={inbox}
          usage={usagePill}
          overview={overview}
          watchers={watchersView}
          search={search}
          diff={canDiff && diffOpen && workspace ? diffPanel(workspace.id) : undefined}
          onPalette={() => setDialog("palette")}
          banners={banners}
          dialogs={dialogs}
        />
        </DictationOffer.Provider>
      </DictationEnv.Provider>
    );
  }

  const allPanes = projects.flatMap((p) => p.workspaces.flatMap((w) => w.agents.map((a) => activity(a.pane))));
  const counters = statusCounters(allPanes);
  const project = projects.find((p) => p.workspaces.some((w) => w.ws.id === wsId));
  const crumb =
    deskView === "inbox"
      ? "Inbox"
      : deskView === "overview"
        ? "All agents"
        : deskView === "watchers"
          ? "Watchers"
        : deskView === "search"
          ? "Search"
          : (wsLabel ?? "No workspace");

  return (
    <DictationEnv.Provider value={env}>
      <DictationOffer.Provider value={openDictation}>
      <div className="app">
        <header className="topbar">
          <div className="top-left">
            <span className="mark">
              <Logo />
              perch
            </span>
            <nav className="crumbs" aria-label="Location">
              <span className="crumb-ws">{deskView === "panes" && project ? project.label : machine}</span>
              <span className="sep">/</span>
              <span className="crumb-cur">{crumb}</span>
            </nav>
          </div>
          <div className="seg" role="group" aria-label="View">
            <button
              type="button"
              aria-pressed={deskView === "panes"}
              onClick={() => setDeskView("panes")}
            >
              <Icon name="split" />
              Split
            </button>
            <button
              type="button"
              data-view="overview"
              aria-pressed={deskView === "overview"}
              onClick={() => setDeskView("overview")}
            >
              <Icon name="grid" />
              Overview
              {inboxCount > 0 && <span className="count">{inboxCount}</span>}
            </button>
          </div>
          <div className="top-right">
            <div className="zoom" role="group" aria-label="Zoom">
              <button type="button" className="icon-btn" aria-label="Zoom out" onClick={() => prefs.zoomBy(-1)}>
                <Icon name="minus" />
              </button>
              <button type="button" className="zoom-label" title="Reset zoom" onClick={prefs.zoomReset}>
                {Math.round(prefs.zoom * 100)}%
              </button>
              <button type="button" className="icon-btn" aria-label="Zoom in" onClick={() => prefs.zoomBy(1)}>
                <Icon name="plus" />
              </button>
            </div>
            {usagePill}
            <button
              type="button"
              className="tbtn"
              data-view="inbox"
              aria-pressed={deskView === "inbox"}
              onClick={() => setDeskView(deskView === "inbox" ? "panes" : "inbox")}
            >
              <Icon name="inbox" />
              Inbox
              {inboxCount > 0 && <span className="count">{inboxCount}</span>}
            </button>
          </div>
        </header>
        <div className={sideHidden ? "body side-hidden" : "body"}>
          <Sidebar
            {...sidebar}
            onWorkspace={(id) => {
              setWsId(id);
              setDeskView("panes");
            }}
            onView={(view) => (view === "watchers" ? showWatchers(null) : setDeskView(view))}
          />

          <section className="main" ref={mainBox}>
            {findOpen && <FindBar root={() => mainBox.current} onClose={() => setFindOpen(false)} />}
            {deskView === "panes" && current && (
              <div className="wsbar">
                <span className="wsbar-i">
                  <Icon name={current.agent ? "chat" : "term"} />
                  <span className="strong">{current.title}</span>
                </span>
                {current.branch && (
                  <span className="wsbar-i">
                    <Icon name="branch" />
                    <span className="mono">{current.branch}</span>
                  </span>
                )}
                {workspace?.worktree && (
                  <span className="wsbar-i faint" title={`worktree ${workspace.worktree.path} of ${workspace.worktree.repo}`}>
                    worktree
                  </span>
                )}
                {current.cwd && (
                  <span className="wsbar-i mono faint path" title={current.cwd}>
                    {shortPath(current.cwd)}
                  </span>
                )}
                {canDiff && (
                  <>
                    <span className="spacer" />
                    <button type="button" className="button small-btn" aria-pressed={diffOpen}
                      onClick={() => setDiffOpen(!diffOpen)}>
                      {diffOpen ? "Close diff" : "Open diff"}
                    </button>
                  </>
                )}
              </div>
            )}
            {banners}
            {deskView === "panes" && current?.ring && (
              <div className={`banner ring ${current.ring.kind}`}>
                {current.ring.kind === "attention" ? "Needs you" : "Done"}
                {current.ring.message ? `: ${current.ring.message}` : ""}
              </div>
            )}
            {deskView === "inbox" && (
              <div className="view-head">
                <span className="view-title">Inbox</span>
                <span className="faint">Agent and watcher requests</span>
              </div>
            )}
            {deskView === "inbox" && inbox}
            {deskView === "overview" && overview}
            {deskView === "watchers" && (
              <div className="view-head">
                <span className="view-title">Watchers</span>
                <span className="faint">Watchers and scheduled agents</span>
              </div>
            )}
            {deskView === "watchers" && watchersView}
            {deskView === "search" && search}
            <div className="layout" ref={layoutBox} hidden={deskView !== "panes" || !workspace}>
              <DictationShown.Provider value={deskView === "panes"}>
                {workspace && (
                  <Layout
                    node={workspace.root}
                    path=""
                    panes={panes}
                    focused={focused}
                    host={host}
                    onFocus={focusPane}
                    onRatio={setRatio}
                  />
                )}
              </DictationShown.Provider>
              {canDiff && diffOpen && workspace && diffPanel(workspace.id)}
            </div>
            {(deskView === "home" || (deskView === "panes" && !workspace && live)) && (
              <Home
                key={deskView === "home" && draft ? draft.from : "new"}
                projects={projects}
                env={env}
                draft={deskView === "home" ? draft : null}
                onDiscard={() => setDraft(null)}
                onStart={startFromHome}
                onOpen={(_, pane) => openPane(pane)}
                pickFolder={homeKey}
                onPickDone={() => setHomeKey(null)}
                noFolder={features.includes("chats")}
              />
            )}
          </section>
        </div>
        <footer className="statusbar">
          {envs.list.length ? (
            <EnvStatus envs={envs} live={status.kind === "live"} />
          ) : (
            <span className="st-env">
              <span className={`sd ${status.kind === "live" ? "done" : status.kind === "connecting" ? "working" : "needs"}`} />
              {env}
            </span>
          )}
          {status.kind !== "live" && <StatusLine status={status} />}
          <span className="spacer" />
          {counters.map((c) => (
            <span
              key={c.kind}
              className={`st-count st-${c.kind}${c.zero ? " zero" : ""}`}
              title={c.title}
            >
              <span className={`sd ${c.kind}`} />
              {c.count} {c.label}
            </span>
          ))}
        </footer>
        {dialogs}
      </div>
      </DictationOffer.Provider>
    </DictationEnv.Provider>
  );
}

export function StatusLine({ status }: { status: Status }) {
  switch (status.kind) {
    case "live":
      return <span className="status live">connected</span>;
    case "connecting":
      return <span className="status">connecting...</span>;
    case "offline":
    case "unpaired":
    case "failed":
      return <span className="status off">{status.reason}</span>;
  }
}
