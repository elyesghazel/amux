// Plan usage per provider (#65): what the top bar, the popover and the tray
// show. The numbers are the provider's own report; a window whose reset time
// has passed says nothing any more and is left out until the next report.

import type { PaneMeta, ProviderUsage, UsageWindow } from "./protocol.ts";

/** The providers with a ring of their own: outer and inner. */
export const RINGS = ["claude", "codex"] as const;

export interface UsageRow {
  provider: string;
  fiveHour: UsageWindow | null;
  weekly: UsageWindow | null;
  /** A window is full, or an agent is parked at the limit. */
  atLimit: boolean;
  /** Agents of this provider parked at its limit. */
  paused: PaneMeta[];
  /** The earliest time perch resumes one of them by itself. */
  resumesAt: number | null;
  /** Free limit resets that can be spent; 0 when none or not reported. */
  resets: number;
  attempt: ProviderUsage["reset"] | null;
}

function current(usage: ProviderUsage | undefined, kind: string, now: number): UsageWindow | null {
  const w = usage?.windows.find((w) => w.kind === kind);
  return w && !(w.resets_at && w.resets_at <= now) ? w : null;
}

function parkedOn(pane: PaneMeta, provider: string): boolean {
  const a = pane.agent;
  return !!a?.limit && a.provider === provider && a.limit.provider === provider && !a.busy;
}

/** One row per provider that reported usage or has an agent parked at its
 * limit, Claude and Codex first. `now`: Unix seconds. */
export function usageRows(usage: ProviderUsage[], panes: PaneMeta[], now: number): UsageRow[] {
  const providers = new Set(usage.map((u) => u.provider));
  for (const pane of panes) {
    if (pane.agent && parkedOn(pane, pane.agent.provider)) providers.add(pane.agent.provider);
  }
  const order = (p: string) => {
    const i = (RINGS as readonly string[]).indexOf(p);
    return i < 0 ? RINGS.length : i;
  };
  return [...providers]
    .sort((a, b) => order(a) - order(b) || a.localeCompare(b))
    .map((provider) => {
      const report = usage.find((u) => u.provider === provider);
      const fiveHour = current(report, "five_hour", now);
      const weekly = current(report, "weekly", now);
      const paused = panes.filter((p) => parkedOn(p, provider));
      const times = paused.map((p) => p.agent!.limit!.resume_at).filter((t): t is number => !!t);
      return {
        provider,
        fiveHour,
        weekly,
        atLimit: paused.length > 0 || (fiveHour?.used ?? 0) >= 100 || (weekly?.used ?? 0) >= 100,
        paused,
        resumesAt: times.length ? Math.min(...times) : null,
        resets: report?.resets ?? 0,
        attempt: report?.reset ?? null,
      };
    });
}

/** The share a provider's ring shows: its 5-hour window, full at a limit. */
export function ringShare(row: UsageRow | undefined): number | null {
  if (!row) return null;
  if (row.atLimit) return 100;
  return row.fiveHour?.used ?? row.weekly?.used ?? null;
}

export function agents(n: number): string {
  return n === 1 ? "1 agent" : `${n} agents`;
}

/** What spending one reset will do, for the confirm. */
export function confirmText(row: UsageRow, name: string): { what: string; left: string } {
  const resumes = row.paused.length
    ? ` ${agents(row.paused.length)} paused at the limit ${row.paused.length === 1 ? "resumes" : "resume"}.`
    : "";
  const left = Math.max(0, row.resets - 1);
  return {
    what: `${name}'s limits that a reset covers start over now.${resumes}`,
    left: `${left} of ${row.resets} free ${row.resets === 1 ? "reset" : "resets"} left afterwards. This can't be undone.`,
  };
}
