import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Connection, type Status } from "./connection";
import { PairForm, Unpaired, defaultLabel, takePairCode } from "./pair";
import {
  OUTPUT,
  SNAPSHOT,
  type PaneId,
  type PaneMeta,
  type WorkspaceMeta,
  inputFrame,
  leaves,
} from "./protocol";
import { PaneTerminal } from "./terminal";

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

interface PaneState {
  className: string;
  text: string;
}

function paneState(pane: PaneMeta): PaneState {
  if (pane.ring?.kind === "attention") return { className: "attention", text: "needs you" };
  if (pane.ring?.kind === "done") return { className: "done", text: "done" };
  if (pane.exited !== null) return { className: "exited", text: `exited ${pane.exited}` };
  if (pane.state === "needs_input") return { className: "waiting", text: "waiting" };
  if (pane.state === "done") return { className: "idle", text: "done" };
  return { className: "running", text: "running" };
}

const coarse = window.matchMedia("(pointer: coarse)").matches;

/** Whether this window counts as looking at its pane. A phone that is only
 * watching never takes the PTY size: typing does (docs/v2-daemon.md). */
function windowFocused(): boolean {
  return !coarse && document.visibilityState === "visible" && document.hasFocus();
}

function notificationPermission(): NotificationPermission | "unsupported" {
  return "Notification" in window ? Notification.permission : "unsupported";
}

function Session({ name, onRetry }: { name: string; onRetry(): void }) {
  const [status, setStatus] = useState<Status>({ kind: "connecting" });
  const [env, setEnv] = useState("");
  const [workspaces, setWorkspaces] = useState<WorkspaceMeta[]>([]);
  const [panes, setPanes] = useState<Map<PaneId, PaneMeta>>(new Map());
  const [selected, setSelected] = useState<PaneId | null>(null);
  const [permission, setPermission] = useState(notificationPermission);
  const [notice, setNotice] = useState<string | null>(null);

  const host = useRef<HTMLDivElement>(null);
  const conn = useRef<Connection | null>(null);
  const term = useRef<PaneTerminal | null>(null);
  const selectedRef = useRef<PaneId | null>(null);
  const workspacesRef = useRef<WorkspaceMeta[]>([]);
  selectedRef.current = selected;
  workspacesRef.current = workspaces;

  const sendResize = useCallback(() => {
    const pane = selectedRef.current;
    const dims = term.current?.proposed();
    const ws = workspacesRef.current.find((w) => leaves(w.root).includes(pane ?? -1));
    if (pane === null || !dims || !ws || !conn.current?.live) return;
    conn.current.send({
      t: "resize_report",
      ws: ws.id,
      area: { width: dims.cols, height: dims.rows },
      panes: [{ id: pane, rows: dims.rows, cols: dims.cols }],
    });
  }, []);

  const sendFocus = useCallback(() => {
    const pane = selectedRef.current;
    if (pane === null) return;
    conn.current?.send({ t: "focus", pane, window_focused: windowFocused() });
  }, []);

  // The terminal and the connection live as long as this session.
  useEffect(() => {
    const pane = new PaneTerminal(host.current!, {
      input: (id, data) => conn.current?.sendBinary(inputFrame(id, data)),
      resync: (id) => conn.current?.send({ t: "subscribe", panes: [{ id }] }),
    });
    term.current = pane;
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
            pane.snapshotBegin(message.pane, message.epoch, message.offset, message.rows, message.cols);
            break;
          case "size":
            pane.size(message.pane, message.epoch, message.rows, message.cols);
            break;
          case "ring":
            notify(message.pane, message.title, message.message);
            break;
          case "error":
            setNotice(message.message);
            break;
        }
      },
      frame(frame) {
        if (frame.kind === OUTPUT) pane.frame(frame, false);
        else if (frame.kind === SNAPSHOT) pane.frame(frame, true);
      },
    });
    conn.current = connection;
    connection.open();

    function notify(id: PaneId, title: string, body: string) {
      const looking = id === selectedRef.current && document.visibilityState === "visible";
      if (looking && document.hasFocus()) return;
      if (notificationPermission() !== "granted") return;
      try {
        const n = new Notification(title || "perch", { body, tag: `perch-${id}` });
        n.onclick = () => {
          window.focus();
          setSelected(id);
          n.close();
        };
      } catch {
        // Some mobile browsers only notify through a service worker.
      }
    }

    let timer: number | undefined;
    const observer = new ResizeObserver(() => {
      window.clearTimeout(timer);
      timer = window.setTimeout(sendResize, 80);
    });
    observer.observe(host.current!);
    const onFocus = () => sendFocus();
    window.addEventListener("focus", onFocus);
    window.addEventListener("blur", onFocus);
    document.addEventListener("visibilitychange", onFocus);
    return () => {
      observer.disconnect();
      window.clearTimeout(timer);
      window.removeEventListener("focus", onFocus);
      window.removeEventListener("blur", onFocus);
      document.removeEventListener("visibilitychange", onFocus);
      connection.close();
      pane.dispose();
      conn.current = null;
      term.current = null;
    };
  }, [name, sendResize, sendFocus]);

  // Keep a valid selection: the daemon's last focus, else the first pane.
  useEffect(() => {
    if (selected !== null && panes.has(selected)) return;
    const fallback = workspaces.map((w) => w.focus).find((id) => panes.has(id));
    const next = fallback ?? panes.keys().next().value ?? null;
    if (next !== selected) setSelected(next);
  }, [panes, workspaces, selected]);

  // Follow the selected pane: snapshot, then live output. Runs again after a
  // reconnect, which starts with no subscriptions.
  const live = status.kind === "live";
  useEffect(() => {
    const connection = conn.current;
    if (!live || selected === null || !connection) return;
    term.current?.attach(selected);
    connection.send({ t: "subscribe", panes: [{ id: selected }] });
    sendFocus();
    sendResize();
    return () => connection.send({ t: "unsubscribe", panes: [selected] });
  }, [live, selected, sendFocus, sendResize]);

  // A ring on the pane you are looking at is seen.
  const selectedRing = selected !== null ? panes.get(selected)?.ring?.kind : undefined;
  useEffect(() => {
    if (live && selected !== null && selectedRing && windowFocused()) {
      conn.current?.send({ t: "ack_ring", pane: selected });
    }
  }, [live, selected, selectedRing]);

  const ordered = useMemo(() => {
    const seen = new Set<PaneId>();
    const groups = workspaces.map((ws, index) => {
      const ids = leaves(ws.root).filter((id) => panes.has(id));
      ids.forEach((id) => seen.add(id));
      const label = ws.name ?? `workspace ${index + 1}`;
      return { key: String(ws.id), label, panes: ids.map((id) => panes.get(id)!) };
    });
    const rest = [...panes.values()].filter((p) => !seen.has(p.id));
    if (rest.length) groups.push({ key: "other", label: "other", panes: rest });
    return groups;
  }, [workspaces, panes]);

  const rings = [...panes.values()].filter((p) => p.ring).length;
  useEffect(() => {
    document.title = rings ? `(${rings}) perch` : "perch";
  }, [rings]);

  function choose(id: PaneId) {
    setSelected(id);
    // An explicit pick on a phone counts as having seen the ring.
    if (coarse && panes.get(id)?.ring) conn.current?.send({ t: "ack_ring", pane: id, dismiss: true });
    if (!coarse) window.setTimeout(() => term.current?.focus(), 0);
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

  const current = selected !== null ? panes.get(selected) : undefined;
  return (
    <div className="app">
      <aside className="sidebar">
        <div className="brand">
          perch<span className="env">{env}</span>
        </div>
        <nav>
          {ordered.map((group) => (
            <section key={group.key}>
              <h2>{group.label}</h2>
              <ul>
                {group.panes.map((p) => {
                  const state = paneState(p);
                  return (
                    <li key={p.id}>
                      <button
                        type="button"
                        className={`pane ${state.className}${p.id === selected ? " selected" : ""}`}
                        onClick={() => choose(p.id)}
                        title={p.ring?.message || p.title}
                      >
                        <span className="dot" aria-hidden="true" />
                        <span className="title">
                          {p.parent !== null && <span className="child">sub </span>}
                          {p.title}
                        </span>
                        <span className="state">{state.text}</span>
                        {p.ring?.message && <span className="message">{p.ring.message}</span>}
                      </button>
                    </li>
                  );
                })}
              </ul>
            </section>
          ))}
        </nav>
        <footer>
          {permission === "default" && (
            <button type="button" className="link" onClick={enableNotifications}>
              Enable notifications
            </button>
          )}
          <StatusLine status={status} />
        </footer>
      </aside>

      <header className="topbar">
        <span className="brand">perch</span>
        <select
          aria-label="Pane"
          value={selected ?? ""}
          onChange={(event) => choose(Number(event.target.value))}
        >
          {ordered.flatMap((group) =>
            group.panes.map((p) => (
              <option key={p.id} value={p.id}>
                {(p.ring?.kind === "attention" ? "! " : p.ring ? "* " : "") + p.title} ({paneState(p).text})
              </option>
            )),
          )}
        </select>
        {rings > 0 && <span className="badge">{rings}</span>}
        {permission === "default" && (
          <button type="button" className="link" onClick={enableNotifications}>
            Notify
          </button>
        )}
      </header>

      <section className="main">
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
        {current?.ring && (
          <div className={`banner ring ${current.ring.kind}`}>
            {current.ring.kind === "attention" ? "Needs you" : "Done"}
            {current.ring.message ? `: ${current.ring.message}` : ""}
          </div>
        )}
        <div className="term" ref={host} />
      </section>
    </div>
  );
}

function StatusLine({ status }: { status: Status }) {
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
