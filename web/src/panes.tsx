// The daemon's split tree as nested flex boxes, one xterm.js per leaf, and a
// draggable divider per split that sends the new ratio to the daemon.

import {
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  useEffect,
  useRef,
  useState,
} from "react";
import { type AgentHost, ChatView, type PermissionActions, visible } from "./agent";
import { Icon } from "./icons";
import { type Activity, activity, activityLabel } from "./model";
import { Meters } from "./meters";
import { ModePicker } from "./modes";
import { ThreadMenu } from "./thread-menu";
import { isChatFolder } from "./chats";
import { PortPreview, PortTab, usePanePorts } from "./port-preview";
import { Avatar } from "./sidebar";
import type { Node, PaneId, PaneMeta } from "./protocol";
import { PaneTerminal, type SizeInfo, type TermEvents, type Terminals } from "./terminal";

export interface PaneHost {
  terms: Terminals;
  events: TermEvents;
  live: boolean;
  fontSize: number;
  subscribe(pane: PaneId): void;
  unsubscribe(pane: PaneId): void;
  agents: AgentHost;
  permissions?: PermissionActions;
}

interface LayoutProps {
  node: Node;
  path: string;
  panes: Map<PaneId, PaneMeta>;
  focused: PaneId | null;
  host: PaneHost;
  onFocus(pane: PaneId): void;
  onRatio(path: string, ratio: number): void;
}

export function Layout(props: LayoutProps) {
  const { node, path } = props;
  if ("Leaf" in node) {
    const meta = props.panes.get(node.Leaf);
    return (
      <PaneBox
        key={node.Leaf}
        pane={node.Leaf}
        meta={meta}
        focused={props.focused === node.Leaf}
        host={props.host}
        onFocus={props.onFocus}
      />
    );
  }
  return <SplitBox {...props} node={node} path={path} />;
}

function SplitBox(props: LayoutProps & { node: Extract<Node, { Split: unknown }> }) {
  const { split, ratio, a, b } = props.node.Split;
  const box = useRef<HTMLDivElement>(null);
  const [drag, setDrag] = useState<number | null>(null);
  const shown = drag ?? ratio;
  const row = split === "Horizontal";

  // The daemon's answer replaces the local ratio.
  useEffect(() => setDrag(null), [ratio]);

  function ratioAt(event: ReactPointerEvent) {
    const rect = box.current!.getBoundingClientRect();
    const at = row ? (event.clientX - rect.left) / rect.width : (event.clientY - rect.top) / rect.height;
    return Math.min(0.9, Math.max(0.1, at));
  }

  function down(event: ReactPointerEvent<HTMLDivElement>) {
    if (event.button !== 0) return;
    event.preventDefault();
    event.currentTarget.setPointerCapture(event.pointerId);
    setDrag(ratioAt(event));
  }

  function move(event: ReactPointerEvent<HTMLDivElement>) {
    if (drag === null || !event.currentTarget.hasPointerCapture(event.pointerId)) return;
    setDrag(ratioAt(event));
  }

  function up(event: ReactPointerEvent<HTMLDivElement>) {
    if (drag === null) return;
    event.currentTarget.releasePointerCapture(event.pointerId);
    const next = ratioAt(event);
    setDrag(next);
    if (Math.abs(next - ratio) > 0.002) props.onRatio(props.path, next);
    else setDrag(null);
  }

  function key(event: ReactKeyboardEvent) {
    const step = event.shiftKey ? 0.1 : 0.02;
    const less = row ? "ArrowLeft" : "ArrowUp";
    const more = row ? "ArrowRight" : "ArrowDown";
    if (event.key !== less && event.key !== more) return;
    event.preventDefault();
    const next = Math.min(0.9, Math.max(0.1, shown + (event.key === more ? step : -step)));
    setDrag(next);
    props.onRatio(props.path, next);
  }

  return (
    <div ref={box} className={`split ${row ? "split-h" : "split-v"}${drag !== null ? " dragging" : ""}`}>
      <div className="split-part" style={{ flexGrow: shown }}>
        <Layout {...props} node={a} path={props.path + "a"} />
      </div>
      <div
        className="divider"
        role="separator"
        aria-orientation={row ? "vertical" : "horizontal"}
        aria-valuenow={Math.round(shown * 100)}
        aria-valuemin={10}
        aria-valuemax={90}
        aria-label="Resize split"
        tabIndex={0}
        onPointerDown={down}
        onPointerMove={move}
        onPointerUp={up}
        onPointerCancel={() => setDrag(null)}
        onKeyDown={key}
      />
      <div className="split-part" style={{ flexGrow: 1 - shown }}>
        <Layout {...props} node={b} path={props.path + "b"} />
      </div>
    </div>
  );
}

interface PaneBoxProps {
  pane: PaneId;
  meta: PaneMeta | undefined;
  focused: boolean;
  host: PaneHost;
  onFocus(pane: PaneId): void;
  /** Hide the per-pane title strip (the phone shows one pane with its own header). */
  bare?: boolean;
}

export function PaneBox({ pane, meta, focused, host, onFocus, bare }: PaneBoxProps) {
  const state: Activity = meta ? activity(meta) : "idle";
  const box = useRef<HTMLDivElement>(null);
  // Ports the pane's processes listen on, offered as a preview tab (#47).
  const ports = usePanePorts(pane, host.agents.ports, host.agents.live, box);
  const [previewPort, setPreviewPort] = useState<number | null>(null);
  const trigger = useRef<HTMLElement | null>(null);
  const portTab = ports && (
    <PortTab
      ports={ports.ports}
      open={previewPort}
      onToggle={() => {
        trigger.current = document.activeElement as HTMLElement | null;
        setPreviewPort((open) => (open !== null ? null : (ports.ports[0]?.port ?? null)));
      }}
    />
  );
  function closePreview() {
    setPreviewPort(null);
    trigger.current?.focus({ preventScroll: true });
    trigger.current = null;
  }
  return (
    <div className={`pane-box${focused ? " focused" : ""}`} data-pane={pane} ref={box}>
      {!bare && (
        <div className={`pane-head ${state}`} onMouseDown={() => onFocus(pane)}>
          <span className="pane-tab">
            {meta?.agent ? <Avatar pane={meta} state={state} /> : <Icon name="term" />}
            <span className="title">{meta?.title ?? `pane ${pane}`}</span>
            {meta?.agent ? (
              <>
                <ModePicker
                  provider={meta.agent.provider}
                  mode={meta.agent.permission_mode}
                  variant="badge"
                  disabled={!host.agents.live}
                  cwd={meta.cwd}
                  onPick={(mode, confirm) => host.agents.setMode(pane, mode, confirm)}
                />
                {meta.agent.model && <span className="faint pane-model">{visible(meta.agent.model)}</span>}
              </>
            ) : (
              meta?.fg && meta.fg !== meta.title && <span className="faint mono">{meta.fg}</span>
            )}
          </span>
          {portTab}
          {meta?.agent && <Meters agent={meta.agent} className="m-head" />}
          <span className="state">
            <span className="sd" aria-hidden="true" />
            {activityLabel[state]}
          </span>
          {meta && host.agents.thread && <ThreadMenu meta={meta} live={host.agents.live} onAction={host.agents.thread} onChatMove={host.agents.chatMove && isChatFolder(meta.cwd, host.agents.chatsDir) ? host.agents.chatMove : undefined} />}
        </div>
      )}
      {bare && (meta?.agent || portTab) && (
        <div className="bare-strip">
          {portTab}
          {meta?.agent && <Meters agent={meta.agent} className="m-strip" />}
          {meta?.agent && host.agents.thread && <ThreadMenu meta={meta} live={host.agents.live} onAction={host.agents.thread} onChatMove={host.agents.chatMove && isChatFolder(meta.cwd, host.agents.chatsDir) ? host.agents.chatMove : undefined} />}
        </div>
      )}
      <div className="pane-surface">
        <div className="pane-main">
          {meta?.agent ? (
            <div className="chat-box" onMouseDown={() => onFocus(pane)} onFocus={() => onFocus(pane)}>
              <ChatView key={meta.agent.id} meta={meta} host={host.agents} permissions={host.permissions} />
            </div>
          ) : (
            <TermView pane={pane} host={host} focused={focused} onFocus={onFocus} footer={!bare} />
          )}
        </div>
        {ports?.base && previewPort !== null && (
          <PortPreview
            base={ports.base}
            ports={ports.ports}
            port={previewPort}
            machine={host.agents.machine ?? ""}
            onPort={setPreviewPort}
            onClose={closePreview}
          />
        )}
      </div>
    </div>
  );
}

function TermView({
  pane,
  host,
  focused,
  onFocus,
  footer,
}: {
  pane: PaneId;
  host: PaneHost;
  focused: boolean;
  onFocus(pane: PaneId): void;
  /** Show the size line under the terminal. */
  footer: boolean;
}) {
  const [info, setInfo] = useState<SizeInfo | null>(null);
  const box = useRef<HTMLDivElement>(null);
  const term = useRef<PaneTerminal | null>(null);
  const hostRef = useRef(host);
  hostRef.current = host;
  const onFocusRef = useRef(onFocus);
  onFocusRef.current = onFocus;

  useEffect(() => {
    const { terms, events, fontSize } = hostRef.current;
    const t = new PaneTerminal(box.current!, pane, events, fontSize);
    term.current = t;
    t.onInfo = setInfo;
    terms.add(t);
    const observer = new ResizeObserver(() => terms.onLayout());
    observer.observe(box.current!);
    const focusIn = () => onFocusRef.current(pane);
    const el = box.current!;
    el.addEventListener("focusin", focusIn);
    return () => {
      observer.disconnect();
      el.removeEventListener("focusin", focusIn);
      terms.remove(t);
      term.current = null;
    };
  }, [pane]);

  // Snapshot, then live output; again after every reconnect.
  const live = host.live;
  useEffect(() => {
    if (!live) return;
    const h = hostRef.current;
    term.current?.reset();
    h.subscribe(pane);
    return () => h.unsubscribe(pane);
  }, [live, pane]);

  useEffect(() => {
    term.current?.setFontSize(host.fontSize);
    host.terms.onLayout();
  }, [host.fontSize, host.terms]);

  useEffect(() => {
    if (focused && document.activeElement?.closest(".term") !== box.current) {
      if (!window.matchMedia("(pointer: coarse)").matches) term.current?.focus();
    }
  }, [focused]);

  return (
    <>
      <div className="term" ref={box} />
      {footer && (
        <div className="term-foot">
          {info && <span>{`${info.cols}x${info.rows}`}</span>}
          {info && info.owner !== undefined && <span className="term-owner">{ownerLabel(info)}</span>}
        </div>
      )}
    </>
  );
}

function ownerLabel({ owner, me }: SizeInfo): string {
  if (owner === null) return "size owner: none";
  return `size owner: ${owner === me ? "this window" : "another client"}`;
}
