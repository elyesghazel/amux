// Plan usage per account (#65): what the top bar, the popover and the tray
// show. The numbers are the provider's own report; a window whose reset time
// has passed says nothing any more and is left out until the next report.

import type { PaneMeta, ProviderUsage, UsageWindow } from "./protocol.ts";

/** The providers with a ring of their own: outer and inner. */
export const RINGS = ["claude", "codex"] as const;

export interface UsageRow {
  provider: string;
  /** Null for agents parked at a limit on an account that reported nothing. */
  account: string | null;
  /** The preset of the account's latest report. */
  label: string;
  /** Tells accounts apart; empty while a provider has only one row. */
  suffix: string;
  /** Agents on the account. */
  members: number;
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

/** One row per account that reported usage, plus one per provider for agents
 * parked at a limit on no such account; Claude and Codex first. `now`: Unix
 * seconds. */
export function usageRows(usage: ProviderUsage[], panes: PaneMeta[], now: number): UsageRow[] {
  const known = new Set(usage.flatMap((u) => u.agents));
  const strays = panes.filter((p) => p.agent && !known.has(p.id) && parkedOn(p, p.agent.provider));
  const sources: { provider: string; report?: ProviderUsage; paused: PaneMeta[] }[] = usage.map((report) => ({
    provider: report.provider,
    report,
    paused: panes.filter((p) => report.agents.includes(p.id) && parkedOn(p, report.provider)),
  }));
  for (const provider of new Set(strays.map((p) => p.agent!.provider))) {
    sources.push({ provider, paused: strays.filter((p) => p.agent!.provider === provider) });
  }
  const order = (p: string) => {
    const i = (RINGS as readonly string[]).indexOf(p);
    return i < 0 ? RINGS.length : i;
  };
  return sources
    .sort((a, b) => order(a.provider) - order(b.provider) || a.provider.localeCompare(b.provider))
    .map(({ provider, report, paused }) => {
      const fiveHour = current(report, "five_hour", now);
      const weekly = current(report, "weekly", now);
      const times = paused.map((p) => p.agent!.limit!.resume_at).filter((t): t is number => !!t);
      const several = sources.filter((s) => s.provider === provider).length > 1;
      return {
        provider,
        account: report?.account ?? null,
        label: report?.label ?? "",
        suffix: several ? report?.label || "other" : "",
        members: report?.agents.length ?? paused.length,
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

/** The provider's name, with the account's preset when there are several. */
export function rowName(row: UsageRow, provider: string): string {
  return row.suffix ? `${provider} (${row.suffix})` : provider;
}

/** The share a row's ring shows: its 5-hour window, full at a limit. */
export function ringShare(row: UsageRow | undefined): number | null {
  if (!row) return null;
  if (row.atLimit) return 100;
  return row.fiveHour?.used ?? row.weekly?.used ?? null;
}

/** A provider's ring: the fullest of its accounts. */
export function providerShare(rows: UsageRow[], provider: string): number | null {
  const shares = rows.filter((r) => r.provider === provider).map(ringShare);
  const known = shares.filter((s): s is number => s !== null);
  return known.length ? Math.max(...known) : null;
}

export function agents(n: number): string {
  return n === 1 ? "1 agent" : `${n} agents`;
}

/** What spending one reset will do, for the confirm. */
export function confirmText(row: UsageRow, name: string): { account: string; what: string; left: string } {
  const resumes = row.paused.length
    ? ` ${agents(row.paused.length)} paused at the limit ${row.paused.length === 1 ? "resumes" : "resume"}.`
    : "";
  const left = Math.max(0, row.resets - 1);
  return {
    account: `Spent on the account of the "${row.label}" preset, used by ${agents(row.members)}.`,
    what: `${name}'s limits that a reset covers start over now.${resumes}`,
    left: `${left} of ${row.resets} free ${row.resets === 1 ? "reset" : "resets"} left afterwards. This can't be undone.`,
  };
}
