// The desktop app's environments side by side (#23, screen 44): each is a
// perch daemon. The shell keeps the list and measures them; the page shows it
// and asks to switch. It only ever sees names, never URLs. In a browser there
// is none of this.

import { menuText } from "./tray.ts";

export interface Environment {
  name: string;
  /** The `default` of environments.toml. */
  default: boolean;
  /** The one this window shows. */
  current: boolean;
  /** False for an entry the app can't open (a bad URL in the file). */
  switchable: boolean;
  state: "online" | "offline" | "unknown" | "invalid";
  ms: number | null;
  /** Unix seconds of the first failed try since it last answered. */
  since: number | null;
  /** A fresh measurement is on its way. */
  checking: boolean;
}

export interface Environments {
  list(): Promise<Environment[]>;
  switch(name: string): Promise<unknown>;
}

const count = (value: unknown) => (typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : null);

/** The shell's answer, taken apart field by field. */
export function environmentList(reply: unknown): Environment[] {
  const list = (reply as { list?: unknown } | null)?.list;
  if (!Array.isArray(list)) return [];
  return list.flatMap((raw: Record<string, unknown> | null) => {
    if (!raw || typeof raw.name !== "string" || !raw.name) return [];
    const state = ["online", "offline", "invalid"].includes(raw.state as string) ? raw.state : "unknown";
    return [
      {
        name: raw.name,
        default: raw.default === true,
        current: raw.current === true,
        switchable: raw.switchable === true,
        state: state as Environment["state"],
        ms: count(raw.ms),
        since: count(raw.since),
        checking: raw.checking === true,
      },
    ];
  });
}

/** The short word beside a name. */
export function environmentNote(env: Environment, time: (seconds: number) => string): string {
  switch (env.state) {
    case "online":
      return env.ms === null ? "online" : `${env.ms} ms`;
    case "offline":
      return env.since === null ? "offline" : `offline since ${time(env.since)}`;
    case "invalid":
      return "can't open";
    default:
      return "checking…";
  }
}

export function environmentLabel(name: string): string {
  return menuText(name);
}

/** Ctrl+Alt+1..9 picks the nth. AltGr reports itself as Ctrl+Alt on Windows
 * and types characters with digits on many layouts (AltGr+2 is "@" on a Swiss
 * one): only a key that still is a digit counts. */
export function environmentKey(event: {
  key: string;
  ctrlKey: boolean;
  altKey: boolean;
  shiftKey: boolean;
  metaKey: boolean;
  getModifierState?(key: string): boolean;
}): number | null {
  if (!event.ctrlKey || !event.altKey || event.shiftKey || event.metaKey) return null;
  if (event.getModifierState?.("AltGraph")) return null;
  return /^[1-9]$/.test(event.key) ? Number(event.key) - 1 : null;
}

/** The desktop app's environments, or null in a browser. */
export function desktopEnvironments(): Environments | null {
  if (typeof window === "undefined" || !window.__PERCH_DESKTOP__?.environments) return null;
  const shell = window.__TAURI_INTERNALS__;
  if (!shell) return null;
  return {
    list: async () => environmentList(await shell.invoke("environments", {})),
    switch: (name) => shell.invoke("switch_environment", { name }),
  };
}
