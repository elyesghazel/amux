// The desktop app's tray (#65, screens 42 and 48). The page decides what the
// menu shows, from its settings, and hands the shell a plain description of
// it. The shell only draws it and sends back the id of a clicked entry; every
// action is the page's own, with its own login and confirms.

import { agents, type UsageRow } from "./usage.ts";

export interface TraySettings {
  /** The needs-you count beside the icon. */
  count: boolean;
  needs: boolean;
  working: boolean;
  usage: boolean;
  latency: boolean;
  schedule: boolean;
  actions: boolean;
}

export const TRAY_DEFAULTS: TraySettings = {
  count: true,
  needs: true,
  working: false,
  usage: false,
  latency: false,
  schedule: false,
  actions: false,
};

const KEY = "perch.tray";

export function loadTray(storage: Pick<Storage, "getItem"> | null = safeStorage()): TraySettings {
  try {
    const raw = JSON.parse(storage?.getItem(KEY) ?? "null") as Partial<Record<keyof TraySettings, unknown>> | null;
    const settings = { ...TRAY_DEFAULTS };
    for (const key of Object.keys(settings) as (keyof TraySettings)[]) {
      const value = raw?.[key];
      if (typeof value === "boolean") settings[key] = value;
    }
    return settings;
  } catch {
    return { ...TRAY_DEFAULTS };
  }
}

export function saveTray(settings: TraySettings, storage: Pick<Storage, "setItem"> | null = safeStorage()) {
  try {
    storage?.setItem(KEY, JSON.stringify(settings));
  } catch {
    // Not saved; still applied for this page.
  }
}

function safeStorage(): Storage | null {
  try {
    return typeof localStorage === "undefined" ? null : localStorage;
  } catch {
    return null;
  }
}

export interface TrayItem {
  /** Sent back on a click; an entry without one can't be clicked. */
  id?: string;
  label?: string;
  /** 0-100: drawn as a usage ring before the label. */
  ring?: number;
  separator?: boolean;
}

export interface TrayModel {
  /** Something needs you: the amber dot. */
  attention: boolean;
  /** Shown beside the icon. */
  count: number | null;
  tooltip: string;
  items: TrayItem[];
}

export interface TrayInput {
  env: string;
  /** Agents waiting on you, newest first. */
  needs: { pane: number; name: string; what: string }[];
  working: number;
  rows: (UsageRow & { name: string })[];
  /** Round trip to the daemon in ms, when measured. */
  latency: number | null;
  /** The next scheduled run, when there is one. */
  nextRun: { name: string; at: string } | null;
  time(seconds: number): string;
}

const MAX_NEEDS = 8;
const MAX_LABEL = 72;

/** One line of agent-chosen text for a menu: no control or bidi characters. */
export function menuText(text: string): string {
  const clean = text.replace(/[\u0000-\u001f\u007f-\u009f\u061c\u200b-\u200f\u2028-\u202e\u2060-\u2069\ufeff]+/g, " ").trim();
  const chars = [...clean];
  return chars.length > MAX_LABEL ? `${chars.slice(0, MAX_LABEL - 1).join("")}…` : clean;
}

export function usageLine(row: UsageRow & { name: string }, time: (seconds: number) => string): string {
  if (row.atLimit) return `${row.name}  at limit${row.resumesAt ? `, resumes ${time(row.resumesAt)}` : ""}`;
  const w = row.fiveHour ?? row.weekly;
  if (!w) return `${row.name}  no current report`;
  return `${row.name}  ${w.used}%${w.resets_at ? `, resets ${time(w.resets_at)}` : ""}`;
}

export function trayModel(settings: TraySettings, input: TrayInput): TrayModel {
  const sections: TrayItem[][] = [];
  const waiting = input.needs.length;
  if (settings.needs) {
    const list: TrayItem[] = [{ label: waiting ? `Needs you (${waiting})` : "Nothing needs you" }];
    for (const n of input.needs.slice(0, MAX_NEEDS)) {
      list.push({ id: `open:${n.pane}`, label: menuText(`${n.name}  ${n.what}`) });
    }
    if (waiting > MAX_NEEDS) list.push({ id: "inbox", label: `${waiting - MAX_NEEDS} more in the inbox` });
    sections.push(list);
  }
  const status: TrayItem[] = [];
  if (settings.working) status.push({ label: `${agents(input.working)} working` });
  if (settings.latency && input.latency !== null) status.push({ label: menuText(`${input.env}  ${input.latency} ms`) });
  if (settings.schedule && input.nextRun) {
    status.push({ label: menuText(`Next run: ${input.nextRun.name} ${input.nextRun.at}`) });
  }
  if (status.length) sections.push(status);
  if (settings.usage && input.rows.length) {
    const list: TrayItem[] = [{ label: "Usage" }];
    for (const row of input.rows) {
      list.push({ label: menuText(usageLine(row, input.time)), ring: row.atLimit ? 100 : (row.fiveHour?.used ?? 0) });
      // Only where it helps: at the limit. The popover offers it always.
      if (row.atLimit && row.account && row.resets > 0 && row.attempt?.state !== "pending") {
        list.push({ id: `reset:${row.account}`, label: `Use free reset (1 of ${row.resets})…` });
      }
    }
    sections.push(list);
  }
  if (settings.actions) {
    sections.push([
      { id: "new-task", label: "New task" },
      { id: "inbox", label: waiting ? `Open inbox (${waiting})` : "Open inbox" },
      { id: input.working ? "pause-all" : undefined, label: "Pause all agents…" },
    ]);
  }
  const items = sections.flatMap((s, i) => (i ? [{ separator: true }, ...s] : s));
  return {
    attention: waiting > 0,
    count: settings.count && waiting > 0 ? waiting : null,
    tooltip: menuText(waiting ? `perch ${input.env}: ${waiting} need you` : `perch ${input.env}: all quiet`),
    items,
  };
}

export type TrayAction =
  | { kind: "open"; pane: number }
  | { kind: "reset"; account: string }
  | { kind: "inbox" | "new-task" | "pause-all" | "settings" };

export function trayAction(id: unknown): TrayAction | null {
  if (typeof id !== "string") return null;
  if (id === "inbox" || id === "new-task" || id === "pause-all") return { kind: id };
  if (id === "tray-settings") return { kind: "settings" };
  const open = /^open:(\d{1,9})$/.exec(id);
  if (open) return { kind: "open", pane: Number(open[1]) };
  const reset = /^reset:([0-9a-f]{16})$/.exec(id);
  return reset ? { kind: "reset", account: reset[1] } : null;
}

interface Shell {
  invoke(command: string, args: unknown): Promise<unknown>;
}

declare global {
  interface Window {
    /** Set by the desktop app before the page loads: what it can do. */
    __PERCH_DESKTOP__?: { tray?: boolean; notify?: boolean; environments?: boolean; pairOnLaunch?: boolean };
    __TAURI_INTERNALS__?: Shell;
  }
}

/** The desktop app's tray, or null in a browser. */
export function desktopTray(): ((model: TrayModel) => Promise<unknown>) | null {
  if (typeof window === "undefined" || !window.__PERCH_DESKTOP__?.tray) return null;
  const shell = window.__TAURI_INTERNALS__;
  return shell ? (model) => shell.invoke("tray_update", { model }) : null;
}

export interface DesktopNotice {
  pane: number;
  title: string;
  body: string;
}

/** The desktop app's native notifications, or null in a browser. A click on
 * one comes back as a `perch-open` event with the pane's number. */
export function desktopNotify(): ((notice: DesktopNotice) => Promise<unknown>) | null {
  if (typeof window === "undefined" || !window.__PERCH_DESKTOP__?.notify) return null;
  const shell = window.__TAURI_INTERNALS__;
  return shell ? (notice) => shell.invoke("desktop_notify", { notice }) : null;
}
