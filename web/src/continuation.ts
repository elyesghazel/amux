// Continue an agent in a new thread (#57, screens 17-20): when a pane offers
// it, what the new thread takes over, and the draft the home view opens with.
// Kept free of imports (but types) so node can test it as is.
import type { AgentMeta, PaneId, PaneMeta } from "./protocol";

/** At or past the context share from which the pane offers to continue. */
export function pastContinueAt(agent: AgentMeta, used: number | null): boolean {
  return agent.continue_at !== undefined && agent.continue_at > 0 && used !== null && used >= agent.continue_at;
}

/** The "Continue in new thread" button shows: past the threshold, no brief
 * asked for yet, not parked at a usage limit and not settled already. */
export function offersContinue(agent: AgentMeta, used: number | null): boolean {
  return pastContinueAt(agent, used) && !agent.brief && !agent.limit && !agent.settled;
}

/** Modes that run tools without asking first. A new thread never takes them
 * over on its own: the person picks them again (Bypass with its confirm, #62).
 * Codex's own default is the one its picker calls Auto. */
export function elevatedMode(provider: string, mode: string): boolean {
  if (mode === "bypassPermissions") return true;
  return provider === "codex" ? mode === "default" : mode === "auto";
}

/** The mode the new thread starts in, and the old one when it is not taken
 * over (shown as a hint). */
export function carriedMode(provider: string, mode: string): { mode: string; was: string | null } {
  if (!elevatedMode(provider, mode)) return { mode, was: null };
  return { mode: provider === "codex" ? "untrusted" : "default", was: mode };
}

export interface ContinueDraft {
  /** The pane whose thread is continued. */
  from: PaneId;
  title: string;
  provider: "claude" | "codex";
  model: string | null;
  /** The mode to start in: the old one, or the safe default (see `was`). */
  mode: string;
  /** The old mode, when it was not taken over. */
  was: string | null;
  cwd: string | null;
  branch: string | null;
  /** The brief: the agent's text, shown in the prompt box as text only. */
  text: string;
}

/** The draft for continuing `pane`, once its brief is ready. Nothing in it
 * is sent until the person presses Send. */
export function continueDraft(pane: PaneMeta): ContinueDraft | null {
  const agent = pane.agent;
  const brief = agent?.brief;
  if (!agent || brief?.state !== "ready" || !brief.text) return null;
  if (agent.provider !== "claude" && agent.provider !== "codex") return null;
  const { mode, was } = carriedMode(agent.provider, agent.permission_mode);
  return {
    from: pane.id,
    title: pane.title,
    provider: agent.provider,
    model: agent.model ?? null,
    mode,
    was,
    cwd: pane.cwd,
    branch: pane.branch,
    text: brief.text,
  };
}

/** How many lines a brief has, for "with a brief of 9 lines". */
export function briefLines(text: string): number {
  return text.trim() ? text.trim().split("\n").length : 0;
}
