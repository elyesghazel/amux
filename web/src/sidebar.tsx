// Sidebar: search, views, what needs you, and the project > workspace > agent
// tree with one state ring per agent.

import { type ReactNode } from "react";
import { visible } from "./agent";
import { Icon, ProviderMark } from "./icons";
import { type Activity, type InboxItem, type ProjectView, activity, activityLabel, parkedNote } from "./model";
import type { PaneId, PaneMeta } from "./protocol";
import { ContextHint } from "./meters";
import { BypassBadge } from "./modes";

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
  onView(view: DeskView): void;
  onSearch(): void;
  footer: ReactNode;
}

export function Sidebar(props: SidebarProps) {
  const { items, view } = props;
  const agents = props.projects.reduce(
    (n, p) => n + p.workspaces.reduce((m, w) => m + w.agents.length, 0),
    0,
  );
  return (
    <aside className="sidebar">
      <div className="mx" aria-label="Machine">
        <span className="mx-m is-on" title={props.live ? `Attached to ${props.env}` : `${props.env}: not connected`}>
          <span className={`sd ${props.live ? "done" : "needs"}`} />
          <b>{props.env}</b>
        </span>
      </div>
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
}

export function AgentTree({ projects, selectedWs, focused, onWorkspace, onPane }: TreeProps) {
  if (projects.length === 0) {
    return (
      <nav className="tree">
        <p className="empty muted">No workspaces yet.</p>
      </nav>
    );
  }
  return (
    <nav className="tree" aria-label="Workspaces">
      {projects.map((project) => (
        <section key={project.key} className="proj">
          <h3 className="proj-h" title={project.title}>
            <Icon name="folder" />
            <span className="proj-name">{project.label}</span>
            {/^[/~]/.test(project.title) && <span className="path">{shortPath(project.title)}</span>}
          </h3>
          <ul>
            {project.workspaces.map((w) => {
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
                    <span className="wt-meta">
                      {w.agents.length === 1 ? activityLabel[w.activity] : `${w.agents.length} panes`}
                    </span>
                  </button>
                  {w.agents.length > 0 && (
                    <ul className="agents">
                      {w.agents.map(({ pane, depth }) => {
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
                              <ContextHint meters={pane.agent?.meters} />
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
        </section>
      ))}
    </nav>
  );
}
