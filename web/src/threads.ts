// Settle, archive and pin (#32): which actions a thread offers.

import type { AgentMeta, PaneMeta, ThreadAction } from "./protocol";

/** The daemon puts a thread aside only while nothing is going on in it. */
export function canPutAside(agent: AgentMeta): boolean {
  const brief = agent.brief?.state;
  return !agent.busy && agent.pending.length === 0 && !agent.limit && brief !== "waiting" && brief !== "writing";
}

export interface ThreadChoice {
  action: ThreadAction;
  label: string;
  note: string;
  disabled: boolean;
}

export function threadChoices(agent: AgentMeta): ThreadChoice[] {
  if (agent.archived) {
    return [{ action: "restore", label: "Restore thread", note: "Back into its workspace", disabled: false }];
  }
  const busy = !canPutAside(agent);
  const wait = "Wait until the thread is idle";
  return [
    agent.settled
      ? { action: "restore", label: "Unsettle thread", note: "Back into the list", disabled: false }
      : { action: "settle", label: "Settle thread", note: busy ? wait : "Done for now: folds under Settled", disabled: busy },
    { action: "archive", label: "Archive thread", note: busy ? wait : "Hide it; search still finds it", disabled: busy },
    agent.pinned
      ? { action: "unpin", label: "Unpin thread", note: "Allow automatic archiving", disabled: false }
      : { action: "pin", label: "Pin thread", note: "Never archived automatically", disabled: false },
  ];
}

/** Archived threads, newest pane first. */
export function archivedThreads(panes: Iterable<PaneMeta>): PaneMeta[] {
  return [...panes].filter((p) => p.agent?.archived).sort((a, b) => b.id - a.id);
}
