// What the sidebar's Watchers and Rooms sections list (#99), derived from the
// daemon's messages. Watcher and schedule names are untrusted: shown as text.

import type { ProjectView, Activity } from "./model";
import type { PaneMeta, RunMeta, ScheduleMeta, WatcherItem, WatcherMeta } from "./protocol";

export interface WatchSelection {
  kind: "watcher" | "schedule";
  id: number;
}

export type WatchDot = "needs" | "working" | "done" | "idle" | "parked" | "failed";

export interface WatchRow extends WatchSelection {
  name: string;
  dot: WatchDot;
  /** A short word on where it stands: "1 waits", "ran 06:00, ok". */
  meta: string;
}

const HOUR = 3_600_000;
/** How long a finished run is more worth saying than the next one. */
const RECENT = 12 * HOUR;

function sameDay(a: Date, b: Date): boolean {
  return a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();
}

/** "06:00" today, "Tue 06:00" within a week, else "3 Dec". */
export function when(ms: number, now: number): string {
  const at = new Date(ms);
  const clock = at.toLocaleTimeString("en-GB", { hour: "2-digit", minute: "2-digit" });
  if (sameDay(at, new Date(now))) return clock;
  if (Math.abs(ms - now) < 6 * 24 * HOUR) return `${at.toLocaleDateString("en-GB", { weekday: "short" })} ${clock}`;
  return at.toLocaleDateString("en-GB", { day: "numeric", month: "short" });
}

function waits(n: number): string {
  return n === 1 ? "1 waits" : `${n} wait`;
}

const asks: WatcherItem["status"][] = ["pending", "review", "needs_you"];
const busy: WatcherItem["status"][] = ["starting", "running", "finishing", "publishing"];

function watcherState(watcher: WatcherMeta, now: number): Pick<WatchRow, "dot" | "meta"> {
  const count = (states: WatcherItem["status"][]) => watcher.items.filter((i) => states.includes(i.status)).length;
  const asking = count(asks);
  if (asking) return { dot: "needs", meta: waits(asking) };
  const running = count(busy);
  if (running) return { dot: "working", meta: `${running} running` };
  if (!watcher.enabled) return { dot: "idle", meta: "off" };
  if (watcher.error) return { dot: "failed", meta: "failing" };
  const queued = count(["queued"]);
  if (queued) return { dot: "working", meta: `${queued} queued` };
  const last = watcher.items
    .filter((i) => i.status === "done" || i.status === "failed")
    .sort((a, b) => b.created_ms - a.created_ms)[0];
  if (last) {
    const ok = last.status === "done";
    return { dot: ok ? "done" : "failed", meta: `ran ${when(last.created_ms, now)}, ${ok ? "ok" : "failed"}` };
  }
  if (watcher.last_poll !== undefined) return { dot: "idle", meta: `checked ${when(watcher.last_poll, now)}` };
  return { dot: "idle", meta: "on" };
}

function scheduleState(schedule: ScheduleMeta, now: number): Pick<WatchRow, "dot" | "meta"> {
  const newest: RunMeta | undefined = schedule.runs[0];
  if (newest?.status === "needs_you") return { dot: "needs", meta: waits(1) };
  if (newest?.status === "running") return { dot: "working", meta: "running" };
  if (!schedule.enabled) return { dot: "idle", meta: "off" };
  const last = schedule.runs.find((r) => r.status === "done" || r.status === "failed" || r.status === "limit");
  const at = last ? (last.ended_ms ?? last.started_ms) : 0;
  if (last?.status === "failed") return { dot: "failed", meta: `ran ${when(at, now)}, failed` };
  if (last?.status === "limit") return { dot: "parked", meta: "usage limit" };
  const ran = last && { dot: "done" as const, meta: `ran ${when(at, now)}, ok` };
  if (ran && now - at < RECENT) return ran;
  if (schedule.next_run !== undefined) return { dot: "idle", meta: `next ${when(schedule.next_run, now)}` };
  return ran ?? { dot: "idle", meta: "on" };
}

/** Every watcher and schedule, the ones waiting on an answer first. */
export function watchRows(
  watchers: WatcherMeta[] | null,
  schedules: ScheduleMeta[] | null,
  now: number,
): WatchRow[] {
  const rows: WatchRow[] = [
    ...(watchers ?? []).map((w) => ({ kind: "watcher" as const, id: w.id, name: w.name, ...watcherState(w, now) })),
    ...(schedules ?? []).map((s) => ({ kind: "schedule" as const, id: s.id, name: s.name, ...scheduleState(s, now) })),
  ];
  return rows.sort((a, b) => Number(b.dot === "needs") - Number(a.dot === "needs"));
}

export interface RoomRow {
  /** The thread's pane. */
  pane: PaneMeta;
  ws: number;
  members: PaneMeta[];
  activity: Activity;
}

/** Threads with profiles brought into them (#36), in the sidebar's order. */
export function roomRows(
  projects: ProjectView[],
  activityOf: (pane: PaneMeta) => Activity,
  moreUrgent: (a: Activity, b: Activity) => Activity,
): RoomRow[] {
  const all = projects.flatMap((p) => p.workspaces.flatMap((w) => w.agents.map(({ pane }) => ({ pane, ws: w.ws.id }))));
  return all.flatMap(({ pane, ws }) => {
    if (!pane.agent || pane.agent.profile) return [];
    const members = all.map((m) => m.pane).filter((m) => m.parent === pane.id && m.agent?.profile);
    if (!members.length) return [];
    const activity = members.reduce((acc, m) => moreUrgent(acc, activityOf(m)), activityOf(pane));
    return [{ pane, ws, members, activity }];
  });
}
