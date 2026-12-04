// Context, tokens, cost and run time of an agent, from `AgentMeta.meters`.
// Everything but run time is what the provider reported; what it didn't
// report is left out, never guessed.

import { useEffect, useState } from "react";
import { providerName } from "./agent";
import type { AgentMeta, AgentMeters } from "./protocol";

export function tokenCount(n: number): string {
  if (n < 1000) return String(n);
  if (n < 999_500) return `${Math.round(n / 1000)}k`;
  return `${(n / 1e6).toFixed(n < 9_995_000 ? 2 : 1)}M`;
}

export function duration(ms: number): string {
  if (ms < 1000) return "<1s";
  const s = Math.floor(ms / 1000);
  if (s < 60) return `${s}s`;
  const two = (n: number) => String(n).padStart(2, "0");
  if (s < 3600) return `${Math.floor(s / 60)}m ${two(s % 60)}s`;
  return `${Math.floor(s / 3600)}h ${two(Math.floor(s / 60) % 60)}m`;
}

function percent(tokens: number | undefined, window: number | undefined): number | null {
  if (tokens === undefined || !window) return null;
  return Math.min(100, Math.round((tokens / window) * 100));
}

/** How full the context is, when the provider reported both numbers. */
export function contextPercent(m: AgentMeters | undefined): number | null {
  return percent(m?.context_tokens, m?.context_window);
}

/** Within a tenth of the size at which the provider compacts. */
function nearCompaction(m: AgentMeters): boolean {
  return m.compact_at !== undefined && m.context_tokens !== undefined && m.context_tokens >= m.compact_at * 0.9;
}

/** "84% → 16% (168k → 31k tokens)", as far as the sizes are known. */
export function compactionSizes(pre: unknown, post: unknown, window: unknown): string {
  const sizes = [pre, post].map((n) => (typeof n === "number" ? n : undefined));
  const [from, to] = sizes;
  if (from === undefined && to === undefined) return "";
  const w = typeof window === "number" ? window : undefined;
  const tokens =
    from !== undefined && to !== undefined
      ? `${tokenCount(from)} → ${tokenCount(to)} tokens`
      : from !== undefined
        ? `at ${tokenCount(from)} tokens`
        : `to ${tokenCount(to!)} tokens`;
  const [a, b] = sizes.map((n) => percent(n, w));
  return a !== null && b !== null ? `${a}% → ${b}% (${tokens})` : tokens;
}

export function compactedHow(trigger: unknown): string {
  return trigger === "auto" ? "Context compacted automatically" : trigger === "manual" ? "Context compacted on request" : "Context compacted";
}

function money(micro: number): string {
  const usd = micro / 1e6;
  return `$${usd.toFixed(usd > 0 && usd < 0.01 ? 4 : 2)}`;
}

/** The session cost, naming who reported it after a handoff. */
function costText(agent: AgentMeta): string | null {
  const cost = agent.meters?.cost;
  // A zero is what a session that hasn't been billed reports.
  if (!cost || cost.micro_usd === 0) return null;
  const from = cost.provider === agent.provider ? "" : `${providerName(cost.provider)} `;
  return `${from}${money(cost.micro_usd)}`;
}

/** The time now, ticking once a second while a turn runs. */
export function useNow(running: number | undefined): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (running === undefined) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [running]);
  return now;
}

function RunTime({ meters }: { meters: AgentMeters }) {
  const started = meters.turn_started_ms;
  const now = useNow(started);
  // The daemon's clock started the turn; a client behind it shows 0.
  const running = started === undefined ? 0 : Math.max(0, now - started);
  const turn = started === undefined ? meters.last_turn_ms : running;
  if (turn === undefined) return null;
  return (
    <span className="m-time" title="Run time measured by perch, waiting for approval included">
      <span className="m-turn">
        {started === undefined ? "last turn" : "turn"} {duration(turn)} ·{" "}
      </span>
      total {duration(meters.run_ms + running)}
    </span>
  );
}

/** Past the share from which the pane offers a new thread (#57): amber. */
function pastContinue(meters: AgentMeters | undefined, continueAt: number | undefined): boolean {
  const used = contextPercent(meters);
  return !!continueAt && used !== null && used >= continueAt;
}

function Bar({ meters, warn }: { meters: AgentMeters; warn: boolean }) {
  const used = contextPercent(meters);
  if (used === null) return null;
  const at = percent(meters.compact_at, meters.context_window);
  return (
    <span className={`m-bar${warn || nearCompaction(meters) ? " near" : ""}`} aria-hidden="true">
      <span className="m-fill" style={{ width: `${used}%` }} />
      {at !== null && <span className="m-mark" style={{ left: `${at}%` }} />}
    </span>
  );
}

function Context({ meters, continueAt }: { meters: AgentMeters; continueAt?: number }) {
  const { context_tokens: tokens, context_window: window } = meters;
  if (tokens === undefined) return null;
  const used = contextPercent(meters);
  const warn = pastContinue(meters, continueAt);
  const title = window
    ? `Context: ${tokens.toLocaleString()} of ${window.toLocaleString()} tokens`
    : `Context: ${tokens.toLocaleString()} tokens (window not reported)`;
  return (
    <span className={`m-ctx${warn ? " warn" : ""}`} title={warn ? `${title}. Past ${continueAt}%: a new thread keeps more detail` : title}>
      <Bar meters={meters} warn={warn} />
      <span>
        {used === null ? `context ${tokenCount(tokens)}` : `context ${used}%`}
        {window ? (
          <span className="m-size">
            {" "}
            · {tokenCount(tokens)}/{tokenCount(window)}
          </span>
        ) : null}
      </span>
    </span>
  );
}

function Compacted({ meters }: { meters: AgentMeters }) {
  const c = meters.compaction!;
  const sizes = compactionSizes(c.pre_tokens, c.post_tokens, meters.context_window);
  return (
    <span className="m-compacted" title={`${compactedHow(c.trigger)}${sizes ? `: ${sizes}` : ""}`}>
      compacted{c.count > 1 ? ` ×${c.count}` : ""}
    </span>
  );
}

/** The sidebar's hint: how full an agent's context is. */
export function ContextHint({ meters, continueAt }: { meters: AgentMeters | undefined; continueAt?: number }) {
  const used = contextPercent(meters);
  if (used === null) return null;
  const warn = pastContinue(meters, continueAt) || nearCompaction(meters!);
  return (
    <span className={`ag-ctx${warn ? " near" : ""}`} title={`Context ${used}% full`}>
      {used}%<span className="sr"> context used</span>
    </span>
  );
}

/** The meters of one agent in a line; nothing when nothing is known. */
export function Meters({ agent, className }: { agent: AgentMeta; className: string }) {
  const m = agent.meters;
  if (!m) return null;
  const cost = costText(agent);
  const at = percent(m.compact_at, m.context_window);
  if (m.context_tokens === undefined && !m.compaction && m.total_tokens === undefined && !cost && m.last_turn_ms === undefined && m.turn_started_ms === undefined) {
    return null;
  }
  return (
    <span className={`meters ${className}`}>
      <Context meters={m} continueAt={agent.continue_at} />
      {at !== null && (
        <span className="m-at" title={`Compacts on its own at about ${tokenCount(m.compact_at!)} tokens`}>
          compacts at ~{at}%
        </span>
      )}
      {m.compaction && <Compacted meters={m} />}
      {m.total_tokens !== undefined && (
        <span className="m-sum" title="Tokens the provider session used in total, cached ones included">
          {tokenCount(m.total_tokens)} tokens used
        </span>
      )}
      {cost && (
        <span className="m-cost" title="Session cost so far, as the provider estimates it">
          {cost}
        </span>
      )}
      <RunTime meters={m} />
    </span>
  );
}
