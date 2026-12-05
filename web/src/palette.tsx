// Ctrl+K: one list of everything you can do or jump to, filtered as you type.
// Also the settings dialog it opens.

import { DictationSettings } from "./dictate-settings";
import { MemorySettings } from "./memory";
import { Fragment, type KeyboardEvent, type ReactNode, useEffect, useMemo, useRef, useState } from "react";
import { agents } from "./usage";
import { Icon, type IconName, ProviderMark } from "./icons";
import { type PrefsApi, ZOOM_MAX, ZOOM_MIN } from "./prefs";
import type { PaneMeta, ReplyResult, Request } from "./protocol";
import { McpSettings } from "./mcp-settings";
import { ProvidersSettings } from "./providers";
import { RemoteSettings } from "./remote";
import type { SetupStep } from "./setup";
import type { Binding, Host } from "./keymap";
import { ShortcutSettings } from "./shortcut-settings";
import { desktopTray } from "./tray";
import { TraySection } from "./tray-settings";
import { Avatar } from "./sidebar";

export interface PaletteItem {
  id: string;
  group: string;
  label: string;
  hint?: string;
  /** The keyboard shortcut that runs it here (#111). */
  keys?: string;
  icon?: IconName | "claude" | "codex";
  /** An entry that goes to this pane: shown with its avatar. */
  pane?: PaneMeta;
  /** Moves focus somewhere new (opens a pane or a view). */
  opens?: boolean;
  run(): void;
}

/** `>` narrows the list to commands, `@` to agents and terminals. */
function scoped(items: PaletteItem[], query: string): PaletteItem[] {
  const prefix = query.trimStart()[0];
  const wanted =
    prefix === ">" ? items.filter((i) => !i.pane) : prefix === "@" ? items.filter((i) => i.pane) : items;
  const rest = prefix === ">" || prefix === "@" ? query.trimStart().slice(1) : query;
  const words = rest.toLowerCase().split(/\s+/).filter(Boolean);
  return wanted.filter((item) => matches(item, words));
}

/** Every word of the query appears in the label or the hint. */
function matches(item: PaletteItem, words: string[]): boolean {
  const text = `${item.group} ${item.label} ${item.hint ?? ""}`.toLowerCase();
  return words.every((w) => text.includes(w));
}

export function Dialog({ label, onClose, children, className, restore }: {
  label: string;
  onClose(): void;
  children: ReactNode;
  className: string;
  /** Whether to give focus back on close; an item that opens a pane focuses it. */
  restore?: { current: boolean };
}) {
  // Give focus back (e.g. to the terminal) when the dialog closes.
  useEffect(() => {
    const before = document.activeElement;
    return () => {
      if (restore && !restore.current) return;
      if (before instanceof HTMLElement && before.isConnected) before.focus();
    };
  }, [restore]);
  return (
    <div
      className="backdrop"
      onPointerDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <div className={`dialog ${className}`} role="dialog" aria-modal="true" aria-label={label}>
        {children}
      </div>
    </div>
  );
}

/** Asks before interrupting every running turn (the tray's "Pause all"). */
export function PauseAll({ busy, live, onPause, onClose }: {
  busy: number[];
  live: boolean;
  onPause(panes: number[]): void;
  onClose(): void;
}) {
  return (
    <Dialog label="Pause all agents" onClose={onClose} className="settings wt-dialog">
      <div onKeyDown={(e) => e.key === "Escape" && onClose()}>
        <h2>Pause all agents?</h2>
        <p className="muted small">
          {busy.length === 0
            ? "No agent is working right now."
            : `Interrupts the running turn of ${agents(busy.length)}. Work in progress stops where it is.`}
        </p>
        <div className="dialog-actions">
          <button type="button" className="button quiet" autoFocus onClick={onClose}>
            Cancel
          </button>
          <button
            type="button"
            className="button primary"
            disabled={!live || busy.length === 0}
            onClick={() => {
              onPause(busy);
              onClose();
            }}
          >
            Pause all
          </button>
        </div>
      </div>
    </Dialog>
  );
}

export function Palette({ items, onClose }: { items: PaletteItem[]; onClose(): void }) {
  const [query, setQuery] = useState("");
  const [index, setIndex] = useState(0);
  const input = useRef<HTMLInputElement>(null);
  const list = useRef<HTMLUListElement>(null);
  const restore = useRef(true);

  const shown = useMemo(() => scoped(items, query), [items, query]);
  const active = Math.min(index, Math.max(0, shown.length - 1));

  useEffect(() => input.current?.focus(), []);
  useEffect(() => {
    list.current?.querySelector(`[data-index="${active}"]`)?.scrollIntoView({ block: "nearest" });
  }, [active]);

  function run(item: PaletteItem | undefined) {
    if (!item) return;
    restore.current = !item.opens;
    onClose();
    item.run();
  }

  function onKey(event: KeyboardEvent) {
    switch (event.key) {
      case "ArrowDown":
        event.preventDefault();
        setIndex((active + 1) % Math.max(1, shown.length));
        break;
      case "ArrowUp":
        event.preventDefault();
        setIndex((active - 1 + shown.length) % Math.max(1, shown.length));
        break;
      case "Enter":
        event.preventDefault();
        run(shown[active]);
        break;
      case "Escape":
        event.preventDefault();
        onClose();
        break;
    }
  }

  return (
    <Dialog label="Command palette" onClose={onClose} className="palette" restore={restore}>
      <div className="pal-in">
        <Icon name="search" />
        <input
          ref={input}
          value={query}
          onChange={(event) => {
            setQuery(event.target.value);
            setIndex(0);
          }}
          onKeyDown={onKey}
          placeholder="Type a command or an agent"
          aria-label="Command or agent"
          role="combobox"
          aria-expanded="true"
          aria-controls="palette-list"
          aria-activedescendant={shown.length ? `palette-${shown[active].id}` : undefined}
          autoComplete="off"
          spellCheck={false}
        />
        <kbd>Esc</kbd>
      </div>
      <ul id="palette-list" ref={list} role="listbox" aria-label="Results">
        {shown.map((item, i) => (
          <Fragment key={item.id}>
            {(i === 0 || shown[i - 1].group !== item.group) && (
              <li role="presentation" className="pal-g">
                {item.group}
              </li>
            )}
            <li
              id={`palette-${item.id}`}
              role="option"
              aria-selected={i === active}
              data-index={i}
              className={i === active ? "active" : undefined}
              onPointerMove={() => i !== active && setIndex(i)}
              onClick={() => run(item)}
            >
              <span className="lead" aria-hidden="true">
                {item.pane ? (
                  <Avatar pane={item.pane} />
                ) : item.icon === "claude" || item.icon === "codex" ? (
                  <ProviderMark provider={item.icon} />
                ) : (
                  item.icon && <Icon name={item.icon} />
                )}
              </span>
              <span className="label">{item.label}</span>
              {item.hint && <span className="hint muted">{item.hint}</span>}
              {item.keys && <kbd className="pal-keys">{item.keys}</kbd>}
            </li>
          </Fragment>
        ))}
        {!shown.length && <li className="none muted">Nothing matches.</li>}
      </ul>
      <div className="pal-foot" aria-hidden="true">
        <kbd>↑</kbd>
        <kbd>↓</kbd>
        <span>move</span>
        <kbd>Enter</kbd>
        <span>run</span>
        <kbd>&gt;</kbd>
        <span>commands only</span>
        <kbd>@</kbd>
        <span>agents only</span>
      </div>
    </Dialog>
  );
}

interface SettingsProps {
  prefs: PrefsApi;
  keyHost: Host;
  keyMac: boolean;
  bindings: readonly Binding[];
  request(req: Request): Promise<ReplyResult>;
  live: boolean;
  env: string;
  notifications: NotificationPermission | "unsupported";
  onNotifications(): void;
  /** Opened at this section. */
  section?: string | null;
  openMemorySource(agent: string, event: number): void;
  memorySourceTitle(agent: string): string | undefined;
  /** Open the setup wizard (#35), at a step. */
  onSetup(step?: SetupStep): void;
  /** Sign one provider account in, in a terminal pane (#76). */
  onSignIn(preset: string): Promise<string | null>;
  onClose(): void;
}

const sections = [
  { id: "appearance", name: "Appearance", icon: "sliders" },
  { id: "providers", name: "Providers", icon: "users" },
  { id: "mcp", name: "MCP and skills", icon: "link" },
  { id: "dictation", name: "Dictation", icon: "mic" },
  { id: "memory", name: "Memory", icon: "book" },
  { id: "remote", name: "Remote access", icon: "globe" },
  { id: "devices", name: "Devices", icon: "phone" },
  { id: "notifications", name: "Notifications", icon: "inbox" },
  { id: "tray", name: "Tray", icon: "monitor" },
] as const;

export function Settings({
  prefs, keyHost, keyMac, bindings, request, live, env, notifications, onNotifications,
  section, openMemorySource, memorySourceTitle, onSetup, onSignIn, onClose,
}: SettingsProps) {
  const first = useRef<HTMLButtonElement>(null);
  const shortcutsTab = useRef<HTMLButtonElement>(null);
  const [shortcuts, setShortcuts] = useState(section === "shortcuts");
  useEffect(() => {
    if (section === "shortcuts") shortcutsTab.current?.focus();
    else {
      first.current?.focus();
      if (section) document.getElementById(`set-${section}`)?.scrollIntoView({ block: "start" });
    }
  }, [section]);
  return (
    <Dialog label="Settings" onClose={onClose} className="settings app-settings">
      <div
        onKeyDown={(event) => {
          if (event.key === "Escape") onClose();
        }}
      >
        <div className="set-head">
          <h2>Settings</h2>
          <button type="button" className="icon-btn" aria-label="Close settings" onClick={onClose}>
            <Icon name="x" />
          </button>
        </div>
        <div className="segmented settings-tabs" role="group" aria-label="Settings tabs">
          <button type="button" className="button" aria-pressed={!shortcuts} onClick={() => setShortcuts(false)}>General</button>
          <button ref={shortcutsTab} type="button" className="button" aria-pressed={shortcuts} onClick={() => setShortcuts(true)}>Shortcuts</button>
        </div>
        {shortcuts && (
          <div className="set-body set-shortcuts">
            <div className="set-main">
              <ShortcutSettings
                bindings={bindings}
                host={keyHost}
                mac={keyMac}
                overrides={prefs.shortcuts}
                onChange={prefs.setShortcuts}
              />
            </div>
          </div>
        )}
        <div className="set-body" hidden={shortcuts}>
          <nav className="set-nav" aria-label="Settings sections">
            {sections.filter((s) => s.id !== "tray" || desktopTray()).map((s) => (
              <button
                key={s.id}
                type="button"
                onClick={() => document.getElementById(`set-${s.id}`)?.scrollIntoView({ block: "start" })}
              >
                <Icon name={s.icon} />
                {s.name}
              </button>
            ))}
          </nav>
          <div className="set-main">
            <div className="setting">
              <span>Accounts, remote access, pairing, memory, defaults and notifications in one go</span>
              <button type="button" className="button" onClick={() => onSetup()}>
                Run setup
              </button>
            </div>
            <h3 id="set-appearance">Appearance</h3>
        <div className="setting">
          <span>Density</span>
          <div className="segmented" role="group" aria-label="Density">
            {(["comfortable", "compact"] as const).map((d) => (
              <button
                key={d}
                ref={d === "comfortable" ? first : undefined}
                type="button"
                className={`button${prefs.density === d ? " primary" : ""}`}
                aria-pressed={prefs.density === d}
                onClick={() => prefs.setDensity(d)}
              >
                {d === "compact" ? "Compact" : "Comfortable"}
              </button>
            ))}
          </div>
        </div>
        <div className="setting">
          <span>Zoom</span>
          <div className="segmented" role="group" aria-label="Zoom">
            <button
              type="button"
              className="button"
              aria-label="Zoom out"
              disabled={prefs.zoom <= ZOOM_MIN}
              onClick={() => prefs.zoomBy(-1)}
            >
              −
            </button>
            <button type="button" className="button" aria-label="Reset zoom" onClick={prefs.zoomReset}>
              {Math.round(prefs.zoom * 100)}%
            </button>
            <button
              type="button"
              className="button"
              aria-label="Zoom in"
              disabled={prefs.zoom >= ZOOM_MAX}
              onClick={() => prefs.zoomBy(1)}
            >
              +
            </button>
          </div>
        </div>
            <h3 id="set-providers">Providers</h3>
            <ProvidersSettings request={request} live={live} onSignIn={onSignIn} />
            <h3 id="set-mcp">MCP servers and skills</h3>
            <McpSettings request={request} live={live} />
            <h3 id="set-dictation">Dictation</h3>
            <DictationSettings env={env} live={live} request={request} />
            <h3 id="set-memory">Memory</h3>
            <MemorySettings request={request} live={live} sourceTitle={memorySourceTitle} openSource={openMemorySource} />
            <h3 id="set-remote">Remote access</h3>
            <RemoteSettings request={request} live={live} env={env} />
            <h3 id="set-notifications">Notifications</h3>
        <div className="setting">
          <span>Web Push and ntfy</span>
          <button type="button" className="button" onClick={() => onSetup("Notifications")}>
            Set up
          </button>
        </div>
        <div className="setting">
          <span>Notifications</span>
          {notifications === "default" ? (
            <button type="button" className="button" onClick={onNotifications}>
              Enable
            </button>
          ) : (
            <span className="muted">
              {notifications === "granted" ? "on" : notifications === "denied" ? "blocked" : "not supported"}
            </span>
          )}
        </div>
            {desktopTray() && (
              <>
                <h3 id="set-tray">Tray</h3>
                <TraySection env={env} />
              </>
            )}
          </div>
        </div>
      </div>
    </Dialog>
  );
}
