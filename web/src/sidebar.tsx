// Sidebar, grouped by what needs attention (#99): search, Overview and Memory,
// what needs you, the project > workspace > agent tree with one state ring per
// agent, rooms, and the watchers at the bottom above the footer.

import { type ReactNode, useEffect, useRef, useState } from "react";
import { visible } from "./agent";
import { Icon, ProviderMark } from "./icons";
import {
  type Activity,
  type AgentNode,
  type InboxItem,
  type ProjectView,
  activity,
  activityLabel,
  parkedNote,
} from "./model";
import type { PaneId, PaneMeta } from "./protocol";
import { ContextHint } from "./meters";
import { BypassBadge } from "./modes";
import { PrBadge, type PrInfo } from "./ship";
import type { RoomRow, WatchRow, WatchSelection } from "./side-rows";

/** The last two folders of a path: "~/src/perch" stays, "/a/b/c/d" is "…/c/d". */
export function shortPath(path: string): string {
  const parts = path.replace(/\/+$/, "").split("/");
  return parts.length > 3 ? `…/${parts.slice(-2).join("/")}` : path;
}

export type DeskView = "home" | "panes" | "inbox" | "overview" | "watchers" | "search";

/** A round avatar whose ring shows the state: amber needs you, a turning
 * warm arc while working, a closed green ring when done, red after a failed
 * exit, dashed while parked. The provider's mark for agent panes, a prompt
 * for terminals. */
export function Avatar({ pane, state }: { pane: PaneMeta; state?: Activity }) {
  const s = state ?? activity(pane);
  const failed = s === "exited" && pane.exited !== null && pane.exited !== 0;
  return (
    <span className={`av ${s}${failed ? " err" : ""}`} data-p={pane.agent?.provider} aria-hidden="true">
      {pane.agent ? <ProviderMark provider={pane.agent.provider} /> : <Icon name="term" />}
    </span>
  );
}

/** A watcher item waiting on your answer, pinned with the ringed agents. */
export interface WaitingItem {
  key: string;
  name: string;
  title: string;
}

/** The Watchers section; null when the daemon has neither watchers nor schedules. */
export interface WatchSection {
  rows: WatchRow[];
  /** The watcher whose detail is open. */
  selected: WatchSelection | null;
  onOpen(row: WatchRow): void;
  onNew(): void;
  /** Absent when the daemon cannot draft a watcher from words. */
  onDescribe?(): void;
}

export interface SidebarProps {
  /** The machine this page is attached to, shown first (machines first). */
  env: string;
  live: boolean;
  projects: ProjectView[];
  items: InboxItem[];
  approvals: WaitingItem[];
  view: DeskView;
  selectedWs: number | null;
  focused: PaneId | null;
  onWorkspace(ws: number): void;
  onPane(ws: number, pane: PaneId): void;
  archived: PaneMeta[];
  onRestore(pane: PaneMeta): void;
  onView(view: DeskView): void;
  onSearch(): void;
  onNewTask(): void;
  /** How many memories are saved; null while unknown or not readable. */
  memories: number | null;
  onMemory(): void;
  /** Threads with profiles in them; null when the daemon has no rooms. */
  rooms: RoomRow[] | null;
  onNewRoom(): void;
  watch: WatchSection | null;
  onSettings(): void;
  /** Connections attached to the daemon; null when it does not say. */
  clients: number | null;
  /** Extra footer content: the connection state, enabling notifications. */
  footer?: ReactNode;
  /** The desktop app's environments side by side, instead of the one name. */
  machines?: ReactNode;
  /** Pull requests seen per workspace (#83). */
  prs?: Record<number, PrInfo>;
}

export function Sidebar(props: SidebarProps) {
  const { items, approvals, view } = props;
  const agents = props.projects.reduce(
    (n, p) => n + p.workspaces.reduce((m, w) => m + w.agents.length, 0),
    0,
  );
  const waiting = items.length + approvals.length;
  return (
    <aside className="sidebar">
      {props.machines ?? (
        <div className="mx" aria-label="Machine">
          <span className="mx-m is-on" title={props.live ? `Attached to ${props.env}` : `${props.env}: not connected`}>
            <span className={`sd ${props.live ? "done" : "needs"}`} />
            <b>{props.env}</b>
          </span>
        </div>
      )}
      <button type="button" className="search" onClick={props.onSearch}>
        <Icon name="search" />
        <span>Search</span>
        <kbd>Ctrl K</kbd>
      </button>
      <nav className="nav" aria-label="Views">
        <button
          type="button"
          className="nav-row"
          data-view="overview"
          aria-current={view === "overview" ? "page" : undefined}
          onClick={() => props.onView(view === "overview" ? "panes" : "overview")}
        >
          <Icon name="grid" />
          <span className="nav-name">Overview</span>
          <span className="faint num">{agents}</span>
        </button>
        <button type="button" className="nav-row" data-view="memory" onClick={props.onMemory}>
          <Icon name="book" />
          <span className="nav-name">Memory</span>
          {props.memories !== null && <span className="faint num">{props.memories}</span>}
        </button>
      </nav>
      <section className={`needs-list${waiting ? "" : " quiet"}`} aria-label="Needs you">
        <h2 className="group-h">
          Needs you{waiting > 0 && <span className="count">{waiting}</span>}
        </h2>
        {waiting === 0 && <p className="side-none">Nothing needs you</p>}
        {items.map(({ pane, ws }) => (
          <button
            key={pane.id}
            type="button"
            className="ag flat needs"
            onClick={() => props.onPane(ws.id, pane.id)}
            title={visible(pane.ring?.message || pane.last_message || pane.title)}
          >
            <Avatar pane={pane} state="needs" />
            <span className="ag-name">{visible(pane.title)}</span>
            <BypassBadge mode={pane.agent?.permission_mode} />
            <span className="ag-msg">{visible(pane.ring?.message || pane.last_message || "needs you")}</span>
          </button>
        ))}
        {approvals.map((item) => (
          <button
            key={item.key}
            type="button"
            className="ag flat needs"
            onClick={() => props.onView("inbox")}
            title={`${visible(item.name)}: ${visible(item.title)}`}
          >
            <span className="av needs" aria-hidden="true">
              <Icon name="clock" />
            </span>
            <span className="ag-name">{visible(item.name)}</span>
            <span className="ag-msg">{visible(item.title)}</span>
          </button>
        ))}
      </section>
      <div className="side-scroll">
        <SectionHead title="Workspaces" add="New task" onAdd={props.onNewTask} view="home" current={view === "home"} />
        <AgentTree {...props} onHistory={() => props.onView("search")} />
        {props.rooms && <Rooms rooms={props.rooms} focused={view === "panes" ? props.focused : null} onPane={props.onPane} onNew={props.onNewRoom} />}
      </div>
      {props.watch && <WatchList watch={props.watch} open={view === "watchers"} />}
      <SideFoot {...props} />
    </aside>
  );
}

function SectionHead({ title, add, onAdd, view, current }: {
  title: string;
  /** What the + button does. */
  add: string;
  onAdd(): void;
  view?: string;
  current?: boolean;
}) {
  return (
    <div className="group-h">
      <h2>{title}</h2>
      <button
        type="button"
        className="icon-btn side-add"
        aria-label={add}
        title={add}
        data-view={view}
        aria-current={current ? "page" : undefined}
        onClick={onAdd}
      >
        <Icon name="plus" />
      </button>
    </div>
  );
}

function Rooms({ rooms, focused, onPane, onNew }: {
  rooms: RoomRow[];
  focused: PaneId | null;
  onPane(ws: number, pane: PaneId): void;
  onNew(): void;
}) {
  return (
    <section className="side-rooms" aria-label="Rooms">
      <SectionHead title="Rooms" add="New room" onAdd={onNew} />
      {rooms.length === 0 && <p className="side-none">No rooms yet</p>}
      {rooms.map(({ pane, ws, members, activity: state }) => {
        const names = members.map((m) => `@${visible(m.agent!.profile!.handle)}`).join(" ");
        return (
          <button
            key={pane.id}
            type="button"
            className={`srow${pane.id === focused ? " selected" : ""}`}
            onClick={() => onPane(ws, pane.id)}
            title={`${visible(pane.title)}: ${names}`}
          >
            <span className={`sd ${state === "exited" ? "idle" : state}`} aria-hidden="true" />
            <span className="srow-name">{visible(pane.title)}</span>
            <span className="srow-meta">{names}</span>
            <span className="sr">{activityLabel[state]}</span>
          </button>
        );
      })}
    </section>
  );
}

function WatchList({ watch, open }: { watch: WatchSection; open: boolean }) {
  return (
    <section className="side-watch" aria-label="Watchers">
      <SectionHead title="Watchers" add="New watcher" onAdd={watch.onNew} />
      <div className="side-watch-list">
        {watch.rows.map((row) => {
          const selected = open && watch.selected?.kind === row.kind && watch.selected.id === row.id;
          return (
            <button
              key={`${row.kind}-${row.id}`}
              type="button"
              className={`srow ${row.dot}${selected ? " selected" : ""}`}
              data-watch={`${row.kind}-${row.id}`}
              aria-current={selected ? "page" : undefined}
              onClick={() => watch.onOpen(row)}
              title={`${visible(row.name)}: ${row.meta}`}
            >
              <span className={`sd ${row.dot}`} aria-hidden="true" />
              <span className="srow-name">{visible(row.name)}</span>
              <span className="srow-meta">{row.meta}</span>
            </button>
          );
        })}
        {watch.onDescribe && (
          <button type="button" className="srow srow-new" onClick={watch.onDescribe}>
            <Icon name="plus" />
            <span className="srow-name">New watcher - describe it in words</span>
          </button>
        )}
        {!watch.onDescribe && watch.rows.length === 0 && <p className="side-none">No watchers yet</p>}
      </div>
    </section>
  );
}

function SideFoot({ onSettings, archived, onRestore, clients, footer }: SidebarProps) {
  const [open, setOpen] = useState(false);
  const shown = open && archived.length > 0;
  const foot = useRef<HTMLElement>(null);
  // The list floats over the sidebar: Esc or a press elsewhere closes it.
  useEffect(() => {
    if (!shown) return;
    const away = (event: Event) => {
      if (event instanceof KeyboardEvent ? event.key === "Escape" : !foot.current?.contains(event.target as Node))
        setOpen(false);
    };
    document.addEventListener("pointerdown", away);
    document.addEventListener("keydown", away);
    return () => {
      document.removeEventListener("pointerdown", away);
      document.removeEventListener("keydown", away);
    };
  }, [shown]);
  return (
    <footer className="side-foot" ref={foot}>
      {shown && <Archived threads={archived} onRestore={onRestore} />}
      <button type="button" className="icon-btn" aria-label="Settings" title="Settings" onClick={onSettings}>
        <Icon name="sliders" />
      </button>
      <button
        type="button"
        className="foot-btn"
        aria-expanded={shown}
        disabled={archived.length === 0}
        onClick={() => setOpen(!open)}
        title="Hidden threads; History still searches them"
      >
        Archived
        <span className="faint num">{archived.length}</span>
      </button>
      <span className="spacer" />
      {footer}
      {clients !== null && (
        <span className="faint side-clients" title="Connections attached to this perch daemon">
          {clients} {clients === 1 ? "client" : "clients"}
        </span>
      )}
    </footer>
  );
}

interface TreeProps {
  projects: ProjectView[];
  selectedWs: number | null;
  focused: PaneId | null;
  onWorkspace(ws: number): void;
  onPane(ws: number, pane: PaneId): void;
  /** History, offered under a folder's settled threads. */
  onHistory(): void;
  prs?: Record<number, PrInfo>;
}

/** A workspace's agents split into the ones to list and the settled ones
 * (continued in another thread, #57), each with the helpers below it. */
export function splitSettled(agents: AgentNode[]): { shown: AgentNode[]; settled: AgentNode[] } {
  const shown: AgentNode[] = [];
  const settled: AgentNode[] = [];
  let under: number | null = null;
  for (const node of agents) {
    if (under !== null && node.depth > under) {
      settled.push(node);
      continue;
    }
    under = null;
    if (node.pane.agent?.settled) {
      under = node.depth;
      settled.push(node);
    } else shown.push(node);
  }
  return { shown, settled };
}

/** Archived threads (#32): in no workspace until restored. */
function Archived({ threads, onRestore }: { threads: PaneMeta[]; onRestore(pane: PaneMeta): void }) {
  return (
    <div className="side-archived" aria-label="Archived threads">
      <ul className="agents settled-list">
        {threads.map((pane) => (
          <li key={pane.id}>
            <button
              type="button"
              className="ag flat is-settled"
              onClick={() => onRestore(pane)}
              title={`Restore ${visible(pane.title)}`}
            >
              <Avatar pane={pane} />
              <span className="ag-name">{visible(pane.title)}</span>
              <span className="ag-msg">{visible(pane.last_message || "") || "archived"}</span>
              <span className="ag-act">
                <Icon name="refresh" />
                <span className="sr">Restore</span>
              </span>
            </button>
          </li>
        ))}
      </ul>
    </div>
  );
}

export function AgentTree({ projects, selectedWs, focused, onWorkspace, onPane, onHistory, prs }: TreeProps) {
  const [openSettled, setOpenSettled] = useState<Set<string>>(() => new Set());
  if (projects.length === 0) {
    return (
      <nav className="tree">
        <p className="side-none">No workspaces yet</p>
      </nav>
    );
  }
  return (
    <nav className="tree" aria-label="Workspaces">
      {projects.map((project) => {
        const parts = project.workspaces.map((w) => ({ w, ...splitSettled(w.agents) }));
        const settled = parts.flatMap(({ w, settled }) => settled.map((node) => ({ ws: w.ws.id, node })));
        const showSettled = openSettled.has(project.key);
        return (
        <section key={project.key} className="proj">
          <h3 className="proj-h" title={project.title}>
            <Icon name="folder" />
            <span className="proj-name">{project.label}</span>
            {/^[/~]/.test(project.title) && <span className="path">{shortPath(project.title)}</span>}
          </h3>
          <ul>
            {parts.map(({ w, shown }) => {
              const selected = w.ws.id === selectedWs;
              return (
                <li key={w.ws.id} className={`wt${selected ? " active" : ""}`}>
                  <button
                    type="button"
                    className={`wt-h ${w.activity}`}
                    aria-current={selected ? "true" : undefined}
                    onClick={() => onWorkspace(w.ws.id)}
                    title={w.ws.worktree ? `${w.label} · worktree ${w.ws.worktree.branch} at ${w.ws.worktree.path}` : w.label}
                  >
                    <span className="sd" aria-hidden="true" />
                    {w.ws.worktree && !w.ws.name ? (
                      // Unnamed worktree workspaces go by their branch.
                      <span className="wt-name wt-branch">
                        <Icon name="branch" />
                        {w.ws.worktree.branch}
                      </span>
                    ) : (
                      <span className="wt-name">{w.label}</span>
                    )}
                    {w.ws.worktree && w.ws.name && (
                      <span className="wt-tree" title={`worktree ${w.ws.worktree.path}`}>
                        <Icon name="branch" />
                        <span>{w.ws.worktree.branch}</span>
                      </span>
                    )}
                    {prs?.[w.ws.id] && <PrBadge pr={prs[w.ws.id]} />}
                    <span className="wt-meta">
                      {shown.length === 1
                        ? activityLabel[w.activity]
                        : shown.length === 0 && w.agents.length > 0
                          ? "settled"
                          : `${shown.length} panes`}
                    </span>
                  </button>
                  {shown.length > 0 && (
                    <ul className="agents">
                      {shown.map(({ pane, depth }) => {
                        const state = activity(pane);
                        const current = selected && pane.id === focused;
                        const note =
                          state === "parked" ? parkedNote(pane) : visible(pane.ring?.message || pane.last_message || "");
                        return (
                          <li key={pane.id}>
                            <button
                              type="button"
                              className={`ag ${state}${current ? " selected" : ""}${depth > 0 ? " sub" : ""}`}
                              style={depth > 1 ? { paddingLeft: `${2.125 + depth * 1.125}rem` } : undefined}
                              onClick={() => onPane(w.ws.id, pane.id)}
                              title={note || visible(pane.title)}
                            >
                              <Avatar pane={pane} state={state} />
                              <span className="ag-name">{visible(pane.title)}</span>
                              <BypassBadge mode={pane.agent?.permission_mode} />
                              <span className="ag-msg">{note || activityLabel[state]}</span>
                              {note && <span className="sr">{activityLabel[state]}</span>}
                              <ContextHint meters={pane.agent?.meters} continueAt={pane.agent?.continue_at} />
                            </button>
                          </li>
                        );
                      })}
                    </ul>
                  )}
                </li>
              );
            })}
          </ul>
          {settled.length > 0 && (
            <>
              <button
                type="button"
                className="settled-h"
                aria-expanded={showSettled}
                onClick={() =>
                  setOpenSettled((open) => {
                    const next = new Set(open);
                    if (!next.delete(project.key)) next.add(project.key);
                    return next;
                  })
                }
                title="Threads put aside"
              >
                <Icon name="chevDown" className="cv" />
                Settled
                <span className="faint">{settled.length}</span>
              </button>
              {showSettled && (
                <ul className="agents settled-list">
                  {settled.map(({ ws, node: { pane } }) => (
                    <li key={pane.id}>
                      <button
                        type="button"
                        className={`ag sub is-settled${ws === selectedWs && pane.id === focused ? " selected" : ""}`}
                        onClick={() => onPane(ws, pane.id)}
                        title={pane.agent?.continued_to ? `Continued in ${visible(pane.agent.continued_to.title)}` : visible(pane.title)}
                      >
                        <Avatar pane={pane} />
                        <span className="ag-name">{visible(pane.title)}</span>
                        <span className="ag-msg">{visible(pane.last_message || "") || "settled"}</span>
                      </button>
                    </li>
                  ))}
                  <li>
                    <button type="button" className="ag sub is-settled settled-more" onClick={onHistory}>
                      <Icon name="chat" />
                      <span className="ag-msg">Search history</span>
                    </button>
                  </li>
                </ul>
              )}
            </>
          )}
        </section>
        );
      })}
    </nav>
  );
}
