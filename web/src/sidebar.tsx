// Project > workspace > agent tree with one state per row.

import { type ReactNode } from "react";
import { visible } from "./agent";
import { type ProjectView, activity, activityLabel } from "./model";
import type { PaneId } from "./protocol";

interface SidebarProps {
  env: string;
  projects: ProjectView[];
  selectedWs: number | null;
  focused: PaneId | null;
  onWorkspace(ws: number): void;
  onPane(ws: number, pane: PaneId): void;
  footer: ReactNode;
  children?: ReactNode;
}

export function Sidebar(props: SidebarProps) {
  return (
    <aside className="sidebar">
      <div className="brand">
        perch<span className="env">{props.env}</span>
      </div>
      {props.children}
      <AgentTree {...props} />
      <footer>{props.footer}</footer>
    </aside>
  );
}

export function AgentTree({ projects, selectedWs, focused, onWorkspace, onPane }: SidebarProps) {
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
        <section key={project.key}>
          <h2 title={project.title}>{project.label}</h2>
          <ul>
            {project.workspaces.map((w) => {
              const selected = w.ws.id === selectedWs;
              const single = w.agents.length === 1 ? w.agents[0].pane : null;
              const lead =
                w.agents.find((a) => activity(a.pane) === w.activity)?.pane ?? w.agents[0]?.pane;
              const note = visible(lead?.ring?.message || lead?.last_message || "");
              return (
                <li key={w.ws.id}>
                  <button
                    type="button"
                    className={`row ws ${w.activity}${selected ? " selected" : ""}`}
                    aria-current={selected ? "true" : undefined}
                    onClick={() => onWorkspace(w.ws.id)}
                    title={note || w.label}
                  >
                    <span className="dot" aria-hidden="true" />
                    <span className="title">{w.label}</span>
                    <span className="state">
                      {single ? activityLabel[w.activity] : `${w.agents.length} panes`}
                    </span>
                    {note && <span className="message">{note}</span>}
                  </button>
                  {!single && w.agents.length > 0 && (
                    <ul className="agents">
                      {w.agents.map(({ pane, depth }) => {
                        const state = activity(pane);
                        const current = selected && pane.id === focused;
                        return (
                          <li key={pane.id}>
                            <button
                              type="button"
                              className={`row agent ${state}${current ? " selected" : ""}`}
                              style={{ paddingLeft: `${1.1 + depth * 0.9}rem` }}
                              onClick={() => onPane(w.ws.id, pane.id)}
                              title={visible(pane.ring?.message || pane.last_message || pane.title)}
                            >
                              <span className="dot" aria-hidden="true" />
                              <span className="title">
                                {depth > 0 && <span className="child">sub </span>}
                                {pane.title}
                              </span>
                              <span className="state">{activityLabel[state]}</span>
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
