// Per-browser view settings: UI zoom and row density. Kept in localStorage,
// which can be missing or throw (private windows, blocked storage); the
// defaults apply then.

import { useCallback, useEffect, useState } from "react";
import { type KeyOverrides, readOverrides } from "./keymap";

export type Density = "comfortable" | "compact";

export interface Prefs {
  zoom: number;
  density: Density;
}

const KEY = "perch.prefs";
const SHORTCUTS_KEY = "perch.shortcuts";
const defaults: Prefs = { zoom: 1, density: "comfortable" };

export const ZOOM_MIN = 0.7;
export const ZOOM_MAX = 1.6;
const ZOOM_STEP = 0.1;

function clampZoom(zoom: number): number {
  if (!Number.isFinite(zoom)) return 1;
  return Math.round(Math.min(ZOOM_MAX, Math.max(ZOOM_MIN, zoom)) * 10) / 10;
}

function load(): Prefs {
  try {
    const raw = JSON.parse(localStorage.getItem(KEY) ?? "null") as Partial<Prefs> | null;
    return {
      zoom: clampZoom(Number(raw?.zoom ?? 1)),
      density: raw?.density === "compact" ? "compact" : "comfortable",
    };
  } catch {
    return defaults;
  }
}

function save(prefs: Prefs) {
  try {
    localStorage.setItem(KEY, JSON.stringify(prefs));
  } catch {
    // Not saved; still applied for this page.
  }
}

function loadShortcuts(): KeyOverrides {
  try {
    return readOverrides(JSON.parse(localStorage.getItem(SHORTCUTS_KEY) ?? "null"));
  } catch {
    return {};
  }
}

export interface PrefsApi extends Prefs {
  shortcuts: KeyOverrides;
  setShortcuts(shortcuts: KeyOverrides): void;
  zoomBy(steps: number): void;
  zoomReset(): void;
  setDensity(density: Density): void;
}

/** The app scales itself (rem sizes and the terminal font), so the browser's
 * own zoom keeps working on top. */
export function usePrefs(): PrefsApi {
  const [prefs, setPrefs] = useState(load);
  const [shortcuts, applyShortcuts] = useState(loadShortcuts);

  useEffect(() => {
    const sync = (event: StorageEvent) => {
      if (event.key === SHORTCUTS_KEY || event.key === null) applyShortcuts(loadShortcuts());
    };
    window.addEventListener("storage", sync);
    return () => window.removeEventListener("storage", sync);
  }, []);

  const setShortcuts = useCallback((next: KeyOverrides) => {
    applyShortcuts(next);
    try {
      localStorage.setItem(SHORTCUTS_KEY, JSON.stringify(next));
    } catch {
      // Keep using it for this page when storage is unavailable.
    }
  }, []);

  useEffect(() => {
    const root = document.documentElement;
    root.style.setProperty("--zoom", String(prefs.zoom));
    root.dataset.density = prefs.density;
    save(prefs);
  }, [prefs]);

  const zoomBy = useCallback(
    (steps: number) => setPrefs((p) => ({ ...p, zoom: clampZoom(p.zoom + steps * ZOOM_STEP) })),
    [],
  );
  const zoomReset = useCallback(() => setPrefs((p) => ({ ...p, zoom: 1 })), []);
  const setDensity = useCallback((density: Density) => setPrefs((p) => ({ ...p, density })), []);
  return { ...prefs, zoomBy, zoomReset, setDensity, shortcuts, setShortcuts };
}
