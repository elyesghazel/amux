// Below 720 px: the inbox first, the overview, the agent tree, and one
// terminal at a time with a key bar for the keys a phone keyboard lacks.

import { type ReactNode, type PointerEvent as ReactPointerEvent } from "react";
import { Icon, type IconName, Logo } from "./icons";
import { type ProjectView, activity, activityLabel } from "./model";
import { PaneBox, type PaneHost } from "./panes";
import type { PaneId, PaneMeta } from "./protocol";
import { AgentTree } from "./sidebar";
import { BypassBadge } from "./modes";

export type PhoneView = "home" | "inbox" | "overview" | "schedules" | "agents" | "search" | "term";

interface PhoneProps {
  view: PhoneView;
  onView(view: PhoneView): void;
  env: string;
  /** The desktop app's environments, on top of the agent tree. */
  machines?: ReactNode;
  projects: ProjectView[];
  inboxCount: number;
  wsId: number | null;
  focused: PaneId | null;
  current: PaneMeta | undefined;
  /** The current workspace's name, for the terminal header. */
  wsLabel?: string;
  host: PaneHost;
  ctrl: boolean;
  onCtrl(armed: boolean): void;
  onKey(key: Key): void;
  onOpen(pane: PaneId): void;
  archived: PaneMeta[];
  onRestore(pane: PaneMeta): void;
  onWorkspace(ws: number): void;
  home: ReactNode;
  inbox: ReactNode;
  /** The usage pill (#65), with its popover. */
  usage?: ReactNode;
  overview: ReactNode;
  schedules: ReactNode;
  search: ReactNode;
  /** The open diff panel (#41), shown over the terminal. */
  diff?: ReactNode;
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
  const tabs: { id: PhoneView; label: string; icon: IconName; count?: number }[] = [
    { id: "inbox", label: "Inbox", icon: "inbox", count: props.inboxCount },
    { id: "home", label: "New", icon: "plus" },
    { id: "overview", label: "Overview", icon: "grid" },
    { id: "schedules", label: "Schedules", icon: "clock" },
    { id: "agents", label: "Agents", icon: "users" },
    { id: "search", label: "History", icon: "chat" },
    { id: "term", label: "Terminal", icon: "term" },
  ];
  const state = current ? activity(current) : "idle";
  const titles: Record<PhoneView, string> = {
    home: "New task",
    inbox: "Inbox",
    overview: "Overview",
    schedules: "Schedules",
    agents: "Agents",
    search: "History",
    term: "Terminal",
  };
  const menu = (
    <button type="button" className="icon-btn menu" aria-label="Commands" onClick={props.onPalette}>
      <Icon name="search" />
    </button>
  );
  return (
    <div className={`phone view-${view}`}>
      {view === "term" && current ? (
        <header className="ph-head ph-head-term">
          <button type="button" className="icon-btn" aria-label="Back to agents" onClick={() => props.onView("agents")}>
            <Icon name="back" />
          </button>
          <div className="ph-title-s">
            <b>
              {current.title} <BypassBadge mode={current.agent?.permission_mode} />
            </b>
            <span>{[props.wsLabel, current.branch].filter(Boolean).join(" / ") || current.cwd || ""}</span>
          </div>
          <span className={`pill ${state}`}>{activityLabel[state]}</span>
          {menu}
        </header>
      ) : (
        <header className="ph-head">
          <span className="ph-title">{titles[view]}</span>
          {view === "inbox" && props.inboxCount > 0 && <span className="count">{props.inboxCount}</span>}
          <span className="spacer" />
          {props.usage}
          <span className="ph-env">
            <Logo />
            {props.env}
          </span>
          {menu}
        </header>
      )}
      {props.banners}

      {view === "home" && props.home}
      {view === "inbox" && props.inbox}
      {view === "overview" && props.overview}
      {view === "schedules" && props.schedules}
      {view === "search" && props.search}

      {view === "agents" && (
        <div className="phone-agents">
          {props.machines}
          <AgentTree
            projects={props.projects}
            selectedWs={props.wsId}
            focused={props.focused}
            onWorkspace={(ws) => {
              props.onWorkspace(ws);
              props.onView("term");
            }}
            onPane={(_, pane) => props.onOpen(pane)}
            archived={props.archived}
            onRestore={props.onRestore}
          />
          <footer className="phone-footer">{props.footer}</footer>
        </div>
      )}

      {view === "term" && props.diff}
      {view === "term" && !props.diff && (
        <div className="phone-term">
          {current ? (
            <>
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
      {view !== "term" && (
        <nav className="ph-tabs" aria-label="Views">
          {tabs.map((tab) => (
            <button
              key={tab.id}
              type="button"
              data-view={tab.id}
              className={view === tab.id ? "active" : undefined}
              aria-current={view === tab.id ? "page" : undefined}
              onClick={() => props.onView(tab.id)}
            >
              <span className="ph-tab-ic">
                <Icon name={tab.icon} />
                {tab.count ? <span className="count">{tab.count}</span> : null}
              </span>
              {tab.label}
            </button>
          ))}
        </nav>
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
