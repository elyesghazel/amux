// Keeps the desktop app's tray in step with the page (#65) and runs what is
// clicked there. Does nothing in a browser.

import { useEffect, useRef, useState } from "react";
import { providerName } from "./agent";
import type { InboxItem } from "./model";
import { activity, activityLabel } from "./model";
import type { PaneId, PaneMeta, ReplyResult, Request, ScheduleMeta } from "./protocol";
import { type TrayAction, type TraySettings, desktopTray, loadTray, trayAction, trayModel } from "./tray";
import { type UsageRow, rowName } from "./usage";

export const TRAY_CHANGED = "perch-tray-settings";
const LATENCY_EVERY_MS = 30_000;

export interface TrayState {
  env: string;
  live: boolean;
  items: InboxItem[];
  panes: Map<PaneId, PaneMeta>;
  rows: UsageRow[];
  schedules: ScheduleMeta[] | null;
  request(req: Request): Promise<ReplyResult>;
  time(seconds: number): string;
  run(action: TrayAction): void;
}

function waitingFor(pane: PaneMeta): string {
  const asked = pane.agent?.pending[0]?.tool_name;
  return asked ? `wants ${asked}` : pane.ring?.message || activityLabel[activity(pane)];
}

export function useTray(state: TrayState) {
  const send = useRef(desktopTray());
  const [settings, setSettings] = useState<TraySettings>(loadTray);
  const [latency, setLatency] = useState<number | null>(null);
  const run = useRef(state.run);
  run.current = state.run;
  const sent = useRef("");

  useEffect(() => {
    if (!send.current) return;
    const changed = (event: Event) => setSettings((event as CustomEvent<TraySettings>).detail);
    const clicked = (event: Event) => {
      const action = trayAction((event as CustomEvent<unknown>).detail);
      if (action) run.current(action);
    };
    window.addEventListener(TRAY_CHANGED, changed);
    window.addEventListener("perch-tray", clicked);
    return () => {
      window.removeEventListener(TRAY_CHANGED, changed);
      window.removeEventListener("perch-tray", clicked);
    };
  }, []);

  const { request, live } = state;
  useEffect(() => {
    if (!send.current || !settings.latency || !live) {
      setLatency(null);
      return;
    }
    let stop = false;
    const measure = async () => {
      const start = performance.now();
      const result = await request({ op: "presets" });
      if (!stop && "Ok" in result) setLatency(Math.max(1, Math.round(performance.now() - start)));
    };
    void measure();
    const timer = window.setInterval(() => void measure(), LATENCY_EVERY_MS);
    return () => {
      stop = true;
      window.clearInterval(timer);
    };
  }, [settings.latency, live, request]);

  useEffect(() => {
    if (!send.current) return;
    const next = (state.schedules ?? [])
      .filter((s) => s.enabled && s.next_run)
      .sort((a, b) => a.next_run! - b.next_run!)[0];
    const model = trayModel(settings, {
      env: state.env,
      // A parked agent waits for the limit, not for you, unless perch won't
      // resume it by itself.
      needs: state.items
        .filter((i) => activity(i.pane) === "needs" || !i.pane.agent?.limit?.resume_at)
        .map((i) => ({ pane: i.pane.id, name: i.pane.title, what: waitingFor(i.pane) })),
      working: [...state.panes.values()].filter((p) => activity(p) === "working").length,
      rows: state.rows.map((r) => ({ ...r, name: rowName(r, providerName(r.provider)) })),
      latency,
      nextRun: next ? { name: next.name, at: state.time(next.next_run! / 1000) } : null,
      time: state.time,
    });
    const json = JSON.stringify(model);
    if (json === sent.current) return;
    sent.current = json;
    send.current(model).catch(() => {
      sent.current = "";
    });
  }, [settings, latency, state.env, state.items, state.panes, state.rows, state.schedules, state.time]);
}
