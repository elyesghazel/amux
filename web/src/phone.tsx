// Below 720 px: the inbox first, the overview, the agent tree, and one
// terminal at a time with a key bar for the keys a phone keyboard lacks.

import { type ReactNode, type PointerEvent as ReactPointerEvent } from "react";
import { type InboxItem, type ProjectView, activity, activityLabel } from "./model";
import { PaneBox, type PaneHost } from "./panes";
import type { PaneId, PaneMeta } from "./protocol";
import { AgentTree } from "./sidebar";

export type PhoneView = "inbox" | "overview" | "agents" | "term";

interface PhoneProps {
  view: PhoneView;
  onView(view: PhoneView): void;
  env: string;
  projects: ProjectView[];
  items: InboxItem[];
  wsId: number | null;
  focused: PaneId | null;
  current: PaneMeta | undefined;
  host: PaneHost;
  ctrl: boolean;
  onCtrl(armed: boolean): void;
  onKey(key: Key): void;
  onOpen(pane: PaneId): void;
  onWorkspace(ws: number): void;
  inbox: ReactNode;
  overview: ReactNode;
  onPalette(): void;
  banners: ReactNode;
  footer: ReactNode;
  dialogs: ReactNode;
}

export type Key = "esc" | "tab" | "up" | "down" | "left" | "right" | "enter";

const keys: { key: Key; label: string; aria: string }[] = [
  { key: "esc", label: "Esc", aria: "Escape" },
  { key: "tab", label: "Tab", aria: "Tab" },
  { key: "left", label: "←", aria: "Left arrow" },
  { key: "down", label: "↓", aria: "Down arrow" },
  { key: "up", label: "↑", aria: "Up arrow" },
  { key: "right", label: "→", aria: "Right arrow" },
  { key: "enter", label: "↵", aria: "Enter" },
];

/** Keep the on-screen keyboard up: key bar taps must not move focus. */
const keepFocus = (event: ReactPointerEvent) => event.preventDefault();

export function Phone(props: PhoneProps) {
  const { view, current } = props;
  const tabs: { id: PhoneView; label: string; count?: number }[] = [
    { id: "inbox", label: "Inbox", count: props.items.length },
    { id: "overview", label: "Overview" },
    { id: "agents", label: "Agents" },
    { id: "term", label: "Terminal" },
  ];
  const state = current ? activity(current) : "idle";
  return (
    <div className="phone">
      <header className="phone-bar">
        <span className="brand">perch</span>
        <nav className="tabs" aria-label="Views">
          {tabs.map((tab) => (
            <button
              key={tab.id}
              type="button"
              className={`tab${view === tab.id ? " active" : ""}`}
              aria-current={view === tab.id ? "page" : undefined}
              onClick={() => props.onView(tab.id)}
            >
              {tab.label}
              {tab.count ? <span className="count">{tab.count}</span> : null}
            </button>
          ))}
        </nav>
        <button type="button" className="menu" aria-label="Commands" onClick={props.onPalette}>
          Menu
        </button>
      </header>
      {props.banners}

      {view === "inbox" && props.inbox}
      {view === "overview" && props.overview}

      {view === "agents" && (
        <div className="phone-agents">
          <AgentTree
            env={props.env}
            projects={props.projects}
            selectedWs={props.wsId}
            focused={props.focused}
            onWorkspace={(ws) => {
              props.onWorkspace(ws);
              props.onView("term");
            }}
            onPane={(_, pane) => props.onOpen(pane)}
            footer={null}
          />
          <footer className="phone-footer">{props.footer}</footer>
        </div>
      )}

      {view === "term" && (
        <div className="phone-term">
          {current ? (
            <>
              <div className={`pane-head ${state}`}>
                <span className="dot" aria-hidden="true" />
                <span className="title">{current.title}</span>
                <span className="state">{activityLabel[state]}</span>
              </div>
              <PaneBox
                key={current.id}
                pane={current.id}
                meta={current}
                focused
                host={props.host}
                onFocus={() => {}}
                bare
              />
              {!current.agent && (
              <div className="keybar" role="toolbar" aria-label="Terminal keys">
                <button
                  type="button"
                  className={`key${props.ctrl ? " armed" : ""}`}
                  aria-pressed={props.ctrl}
                  onPointerDown={keepFocus}
                  onClick={() => props.onCtrl(!props.ctrl)}
                >
                  Ctrl
                </button>
                {keys.map((k) => (
                  <button
                    key={k.key}
                    type="button"
                    className="key"
                    aria-label={k.aria}
                    onPointerDown={keepFocus}
                    onClick={() => props.onKey(k.key)}
                  >
                    {k.label}
                  </button>
                ))}
              </div>
              )}
            </>
          ) : (
            <p className="empty muted">Pick an agent first.</p>
          )}
        </div>
      )}
      {props.dialogs}
    </div>
  );
}

/** What a key bar key sends, with a sticky Ctrl applied. */
export function keyBytes(key: Key, ctrl: boolean, arrow: (dir: "A" | "B" | "C" | "D", ctrl: boolean) => string) {
  switch (key) {
    case "esc":
      return "\x1b";
    case "tab":
      return "\t";
    case "enter":
      return "\r";
    case "up":
      return arrow("A", ctrl);
    case "down":
      return arrow("B", ctrl);
    case "right":
      return arrow("C", ctrl);
    case "left":
      return arrow("D", ctrl);
  }
}

/** Ctrl plus a typed character, as a terminal sends it. */
export function ctrlChar(data: string): string | null {
  if (data.length !== 1) return null;
  const code = data.toUpperCase().charCodeAt(0);
  if (code >= 0x40 && code <= 0x5f) return String.fromCharCode(code & 0x1f);
  if (data === " ") return "\x00";
  if (data === "?") return "\x7f";
  return null;
}
