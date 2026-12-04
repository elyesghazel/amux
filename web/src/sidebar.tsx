// Sidebar: search, views, what needs you, and the project > workspace > agent
// tree with one state ring per agent.

import { type ReactNode, useState } from "react";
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

/** The last two folders of a path: "~/src/perch" stays, "/a/b/c/d" is "…/c/d". */
export function shortPath(path: string): string {
  const parts = path.replace(/\/+$/, "").split("/");
  return parts.length > 3 ? `…/${parts.slice(-2).join("/")}` : path;
}

export type DeskView = "home" | "panes" | "inbox" | "overview" | "schedules" | "search";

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

interface SidebarProps {
  /** The machine this page is attached to, shown first (machines first). */
  env: string;
  live: boolean;
  projects: ProjectView[];
  items: InboxItem[];
  view: DeskView;
  /** How many schedules; null when the daemon has none (older). */
  schedules: number | null;
  selectedWs: number | null;
  focused: PaneId | null;
  onWorkspace(ws: number): void;
  onPane(ws: number, pane: PaneId): void;
  archived: PaneMeta[];
  onRestore(pane: PaneMeta): void;
  onView(view: DeskView): void;
  onSearch(): void;
  footer: ReactNode;
  /** The desktop app's environments side by side, instead of the one name. */
  machines?: ReactNode;
  /** Pull requests seen per workspace (#83). */
  prs?: Record<number, PrInfo>;
}

export function Sidebar(props: SidebarProps) {
  const { items, view } = props;
  const agents = props.projects.reduce(
    (n, p) => n + p.workspaces.reduce((m, w) => m + w.agents.length, 0),
    0,
  );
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
          data-view="home"
          aria-current={view === "home" ? "page" : undefined}
          onClick={() => props.onView(view === "home" ? "panes" : "home")}
        >
          <Icon name="plus" />
          <span className="nav-name">New task</span>
        </button>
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
        <button
          type="button"
          className="nav-row"
          data-view="inbox"
          aria-current={view === "inbox" ? "page" : undefined}
          onClick={() => props.onView(view === "inbox" ? "panes" : "inbox")}
        >
          <Icon name="inbox" />
          <span className="nav-name">Inbox</span>
          {items.length > 0 ? <span className="count">{items.length}</span> : <span className="faint num">0</span>}
        </button>
        {props.schedules !== null && (
          <button
            type="button"
            className="nav-row"
            data-view="schedules"
            aria-current={view === "schedules" ? "page" : undefined}
            onClick={() => props.onView(view === "schedules" ? "panes" : "schedules")}
          >
            <Icon name="clock" />
            <span className="nav-name">Schedules</span>
            <span className="faint num">{props.schedules}</span>
          </button>
        )}
        <button
          type="button"
          className="nav-row"
          data-view="search"
          aria-current={view === "search" ? "page" : undefined}
          onClick={() => props.onView(view === "search" ? "panes" : "search")}
        >
          <Icon name="chat" />
          <span className="nav-name">History</span>
        </button>
      </nav>
      {items.length > 0 && (
        <section className="needs-list" aria-label="Needs you">
          <h2 className="group-h">
            Needs you<span className="count">{items.length}</span>
          </h2>
          {items.map(({ pane, ws }) => (
            <button
              key={pane.id}
              type="button"
              className="ag flat needs"
              onClick={() => props.onPane(ws.id, pane.id)}
              title={visible(pane.ring?.message || pane.last_message || pane.title)}
            >
              <Avatar pane={pane} state="needs" />
              <span className="ag-name">{pane.title}</span>
              <BypassBadge mode={pane.agent?.permission_mode} />
              <span className="ag-msg">{visible(pane.ring?.message || pane.last_message || "needs you")}</span>
            </button>
          ))}
        </section>
      )}
      <h2 className="group-h">Folders on {props.env}</h2>
      <AgentTree {...props} />
      <footer className="side-foot">{props.footer}</footer>
    </aside>
  );
}

interface TreeProps {
  projects: ProjectView[];
  selectedWs: number | null;
  focused: PaneId | null;
  onWorkspace(ws: number): void;
  onPane(ws: number, pane: PaneId): void;
  /** Archived threads (#32): in no workspace until restored. */
  archived: PaneMeta[];
  onRestore(pane: PaneMeta): void;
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

function Archived({ threads, onRestore }: { threads: PaneMeta[]; onRestore(pane: PaneMeta): void }) {
  const [open, setOpen] = useState(false);
  if (threads.length === 0) return null;
  return (
    <section className="proj">
      <button
        type="button"
        className="settled-h"
        aria-expanded={open}
        onClick={() => setOpen(!open)}
        title="Hidden threads; History still searches them"
      >
        <Icon name="chevDown" className="cv" />
        Archived
        <span className="faint">{threads.length}</span>
      </button>
      {open && (
        <ul className="agents settled-list">
          {threads.map((pane) => (
            <li key={pane.id}>
              <button
                type="button"
                className="ag sub is-settled"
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
      )}
    </section>
  );
}

export function AgentTree({ projects, selectedWs, focused, onWorkspace, onPane, archived, onRestore, prs }: TreeProps) {
  const [openSettled, setOpenSettled] = useState<Set<string>>(() => new Set());
  if (projects.length === 0) {
    return (
      <nav className="tree">
        <p className="empty muted">No workspaces yet.</p>
        <Archived threads={archived} onRestore={onRestore} />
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
                              title={note || pane.title}
                            >
                              <Avatar pane={pane} state={state} />
                              <span className="ag-name">{pane.title}</span>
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
                        title={pane.agent?.continued_to ? `Continued in ${visible(pane.agent.continued_to.title)}` : pane.title}
                      >
                        <Avatar pane={pane} />
                        <span className="ag-name">{visible(pane.title)}</span>
                        <span className="ag-msg">{visible(pane.last_message || "") || "settled"}</span>
                      </button>
                    </li>
                  ))}
                </ul>
              )}
            </>
          )}
        </section>
        );
      })}
      <Archived threads={archived} onRestore={onRestore} />
    </nav>
  );
}
