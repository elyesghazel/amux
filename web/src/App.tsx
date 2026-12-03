import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Connection, type Status } from "./connection";
import { Inbox, type InboxActions } from "./inbox";
import { type Dismissal, buildTree, dismissal, inboxItems, workspaceOf } from "./model";
import { PairForm, Unpaired, defaultLabel, takePairCode } from "./pair";
import { Layout, type PaneHost } from "./panes";
import { type Key, Phone, type PhoneView, ctrlChar, keyBytes } from "./phone";
import {
  OUTPUT,
  SNAPSHOT,
  type Command,
  type PaneId,
  type PaneMeta,
  type ReplyResult,
  type Request,
  type WorkspaceMeta,
  inputFrame,
  leaves,
} from "./protocol";
import { Sidebar } from "./sidebar";
import { type TermEvents, Terminals } from "./terminal";

export function App() {
  const [code, setCode] = useState(takePairCode);
  const [name, setName] = useState(defaultLabel);
  const [session, setSession] = useState(0);

  useEffect(() => {
    const onHash = () => {
      const next = takePairCode();
      if (next) setCode(next);
    };
    window.addEventListener("hashchange", onHash);
    return () => window.removeEventListener("hashchange", onHash);
  }, []);

  if (code) {
    return (
      <PairForm
        code={code}
        onPaired={(label) => {
          if (label) setName(label);
          setCode(null);
          setSession((n) => n + 1);
        }}
      />
    );
  }
  return <Session key={session} name={name} onRetry={() => setSession((n) => n + 1)} />;
}

const coarse = window.matchMedia("(pointer: coarse)").matches;
const phoneQuery = window.matchMedia("(max-width: 720px)");

/** iOS keeps the layout viewport when the keyboard opens: size the app to
 * the visual viewport so the key bar stays above the keyboard. */
function useVisualViewport() {
  useEffect(() => {
    const vv = window.visualViewport;
    if (!vv) return;
    const update = () => document.documentElement.style.setProperty("--vvh", `${vv.height}px`);
    update();
    vv.addEventListener("resize", update);
    return () => vv.removeEventListener("resize", update);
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
  return "Notification" in window ? Notification.permission : "unsupported";
}

function Session({ name, onRetry }: { name: string; onRetry(): void }) {
  const phone = usePhone();
  useVisualViewport();
  const [phoneView, setPhoneView] = useState<PhoneView>("inbox");
  const [deskView, setDeskView] = useState<"panes" | "inbox">("panes");
  const [dismissed, setDismissed] = useState<Map<PaneId, Dismissal>>(new Map());
  const [ctrl, setCtrl] = useState(false);
  const ctrlRef = useRef(false);
  ctrlRef.current = ctrl;
  const [status, setStatus] = useState<Status>({ kind: "connecting" });
  const [env, setEnv] = useState("");
  const [workspaces, setWorkspaces] = useState<WorkspaceMeta[]>([]);
  const [panes, setPanes] = useState<Map<PaneId, PaneMeta>>(new Map());
  const [wsId, setWsId] = useState<number | null>(null);
  const [focusByWs, setFocusByWs] = useState<Map<number, PaneId>>(new Map());
  const [permission, setPermission] = useState(notificationPermission);
  const [notice, setNotice] = useState<string | null>(null);

  const conn = useRef<Connection | null>(null);
  const layoutBox = useRef<HTMLDivElement>(null);
  const terms = useMemo(() => new Terminals(), []);
  const nextId = useRef(1);
  const pending = useRef(new Map<number, (result: ReplyResult) => void>());

  const workspace = workspaces.find((w) => w.id === wsId);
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
            setEnv(message.env);
            break;
          case "state":
            setWorkspaces(message.workspaces);
            setPanes(new Map(message.panes.map((p) => [p.id, p])));
            break;
          case "snapshot_begin":
            terms
              .get(message.pane)
              ?.snapshotBegin(message.epoch, message.offset, message.rows, message.cols);
            break;
          case "size":
            terms.get(message.pane)?.size(message.epoch, message.rows, message.cols);
            break;
          case "ring":
            notify(message.pane, message.title, message.message);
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
  }, [name, terms, sendResize, sendFocus]);

  const openPane = useCallback(
    (pane: PaneId) => {
      const ws = workspaceOf(workspaces, pane);
      if (!ws) return;
      setWsId(ws.id);
      setFocusByWs((m) => new Map(m).set(ws.id, pane));
      setPhoneView("term");
      setDeskView("panes");
      // An explicit pick on a phone counts as having seen the ring.
      if (coarse && panes.get(pane)?.ring) conn.current?.send({ t: "ack_ring", pane, dismiss: true });
    },
    [workspaces, panes],
  );

  useEffect(() => {
    const open = (event: Event) => openPane((event as CustomEvent<PaneId>).detail);
    window.addEventListener("perch-open", open);
    return () => window.removeEventListener("perch-open", open);
  }, [openPane]);

  // Keep a valid workspace selected, else the first.
  useEffect(() => {
    if (wsId !== null && workspaces.some((w) => w.id === wsId)) return;
    const next = workspaces[0]?.id ?? null;
    if (next !== wsId) setWsId(next);
  }, [workspaces, wsId]);

  const live = status.kind === "live";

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

  const projects = useMemo(() => buildTree(workspaces, panes), [workspaces, panes]);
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
    }),
    [request],
  );
  const inbox = <Inbox items={items} live={live} actions={inboxActions} />;

  const rings = [...panes.values()].filter((p) => p.ring).length;
  useEffect(() => {
    document.title = rings ? `(${rings}) perch` : "perch";
  }, [rings]);

  const host: PaneHost = useMemo(
    () => ({
      terms,
      events,
      live,
      fontSize: phone ? 12 : 13,
      subscribe: (id) => conn.current?.send({ t: "subscribe", panes: [{ id }] }),
      unsubscribe: (id) => conn.current?.send({ t: "unsubscribe", panes: [id] }),
    }),
    [terms, events, live, phone],
  );

  function focusPane(pane: PaneId) {
    if (wsId === null) return;
    if (focusByWs.get(wsId) !== pane) setFocusByWs((m) => new Map(m).set(wsId, pane));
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

  async function enableNotifications() {
    try {
      setPermission(await Notification.requestPermission());
    } catch {
      setPermission(notificationPermission());
    }
  }

  if (status.kind === "unpaired" || status.kind === "failed") {
    return <Unpaired reason={status.reason} onRetry={onRetry} />;
  }

  const current = focused !== null ? panes.get(focused) : undefined;
  const wsLabel = projects.flatMap((p) => p.workspaces).find((w) => w.ws.id === wsId)?.label;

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
  const footer = (
    <>
      {permission === "default" && (
        <button type="button" className="link" onClick={enableNotifications}>
          Enable notifications
        </button>
      )}
      <StatusLine status={status} />
    </>
  );

  if (phone) {
    return (
      <Phone
        view={phoneView}
        onView={setPhoneView}
        env={env}
        projects={projects}
        items={items}
        wsId={wsId}
        focused={focused}
        current={current}
        host={host}
        ctrl={ctrl}
        onCtrl={setCtrl}
        onKey={pressKey}
        onOpen={openPane}
        onWorkspace={(id) => setWsId(id)}
        inbox={inbox}
        banners={banners}
        footer={footer}
      />
    );
  }

  return (
    <div className="app">
      <Sidebar
        env={env}
        projects={projects}
        selectedWs={wsId}
        focused={focused}
        onWorkspace={(id) => {
          setWsId(id);
          setDeskView("panes");
        }}
        onPane={(_, pane) => openPane(pane)}
        footer={footer}
      >
        <div className="views">
          <button
            type="button"
            className={`view-link${deskView === "inbox" ? " active" : ""}`}
            onClick={() => setDeskView(deskView === "inbox" ? "panes" : "inbox")}
          >
            Inbox
            {items.length > 0 && <span className="count">{items.length}</span>}
          </button>
        </div>
      </Sidebar>

      <section className="main">
        <div className="main-head">
          <span className="ws-name">{deskView === "inbox" ? "Inbox" : (wsLabel ?? "perch")}</span>
          {deskView === "panes" && current && (
            <span className="muted">
              {current.title}
              {current.branch ? ` on ${current.branch}` : ""}
            </span>
          )}
        </div>
        {banners}
        {deskView === "panes" && current?.ring && (
          <div className={`banner ring ${current.ring.kind}`}>
            {current.ring.kind === "attention" ? "Needs you" : "Done"}
            {current.ring.message ? `: ${current.ring.message}` : ""}
          </div>
        )}
        {deskView === "inbox" && inbox}
        <div className="layout" ref={layoutBox} hidden={deskView !== "panes"}>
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
          {!workspace && live && <p className="empty muted">No workspaces. Start one with perch.</p>}
        </div>
      </section>
    </div>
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
