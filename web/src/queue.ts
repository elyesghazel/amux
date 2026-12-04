// The prompt queue (#80): what the composer does with a message, and how
// the queue cards describe and reorder their prompts.
import type { AgentMeta, QueuedPrompt } from "./protocol";

/** A message goes into the queue while a turn runs or others wait in it;
 * otherwise it is sent as a prompt. */
export function composerQueues(agent: Pick<AgentMeta, "busy" | "queue">): boolean {
  return agent.busy || (agent.queue?.length ?? 0) > 0;
}

/** The position one step up or down, or null at an end. */
export function stepTo(queue: QueuedPrompt[], id: number, step: -1 | 1): number | null {
  const at = queue.findIndex((q) => q.id === id);
  if (at < 0) return null;
  const to = at + step;
  return to < 0 || to >= queue.length ? null : to;
}

/** What "Send now" does with this agent: steer the running turn, or start one. */
export function sendNowLabel(agent: Pick<AgentMeta, "busy" | "provider">): { label: string; title: string } {
  if (!agent.busy) return { label: "Send now", title: "Send this one next, now" };
  return steers(agent.provider)
    ? { label: "Steer", title: "Add it to the running turn now" }
    : { label: "Steer", title: "This provider takes no message during a turn" };
}

/** Providers that take a message into a running turn. */
export function steers(provider: string): boolean {
  return provider === "claude" || provider === "codex";
}
