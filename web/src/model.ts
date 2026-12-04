// What the UI derives from the daemon's state message: one state per agent,
// and the project > workspace > agent tree for the sidebar.

import { type PaneId, type PaneMeta, type WorkspaceMeta, leaves } from "./protocol";
import { CHATS_KEY, isChatFolder } from "./chats";

export type Activity = "needs" | "parked" | "working" | "done" | "idle" | "exited";

export const activityLabel: Record<Activity, string> = {
  needs: "needs you",
  parked: "parked",
  working: "working",
  done: "done",
  idle: "idle",
  exited: "exited",
};

/** Most urgent first, for sorting and for a workspace's summary dot. */
const rank: Record<Activity, number> = { needs: 0, parked: 1, working: 2, done: 3, idle: 4, exited: 5 };

export function activity(pane: PaneMeta): Activity {
  // Stopped at a usage limit, waiting for it to reset (or for "Resume now").
  if (pane.agent?.limit && !pane.agent.busy && pane.agent.pending.length === 0) return "parked";
  if (pane.ring?.kind === "attention" || pane.state === "needs_input") return "needs";
  if (pane.exited !== null || pane.state === "exited") return "exited";
  if (pane.working || pane.state === "working") return "working";
  if (pane.ring?.kind === "done" || pane.state === "done") return "done";
  return "idle";
}

export function moreUrgent(a: Activity, b: Activity): Activity {
  return rank[a] <= rank[b] ? a : b;
}

export function byUrgency(a: Activity, b: Activity): number {
  return rank[a] - rank[b];
}

export function basename(path: string): string {
  const trimmed = path.replace(/\/+$/, "");
  return trimmed.slice(trimmed.lastIndexOf("/") + 1) || trimmed || "/";
}

export interface AgentNode {
  pane: PaneMeta;
  depth: number;
}

export interface WorkspaceView {
  ws: WorkspaceMeta;
  label: string;
  activity: Activity;
  /** Panes in layout order, each sub-agent right below its parent. */
  agents: AgentNode[];
}

export interface ProjectView {
  key: string;
  label: string;
  title: string;
  workspaces: WorkspaceView[];
}

/** Like the TUI's `workspace_name`: the given name, else the folder of the
 * focused pane, else its title. */
export function workspaceLabel(ws: WorkspaceMeta, index: number, panes: Map<PaneId, PaneMeta>) {
  if (ws.name) return ws.name;
  const pane = panes.get(ws.focus) ?? panes.get(leaves(ws.root)[0]);
  if (!pane) return `workspace ${index + 1}`;
  if (pane.cwd) return basename(pane.cwd);
  return pane.title;
}

function treeOrder(ids: PaneId[], panes: Map<PaneId, PaneMeta>): AgentNode[] {
  const here = new Set(ids);
  const children = new Map<PaneId, PaneId[]>();
  const roots: PaneId[] = [];
  for (const id of ids) {
    const parent = panes.get(id)!.parent;
    if (parent !== null && here.has(parent) && parent !== id) {
      children.set(parent, [...(children.get(parent) ?? []), id]);
    } else {
      roots.push(id);
    }
  }
  const out: AgentNode[] = [];
  const seen = new Set<PaneId>();
  const visit = (id: PaneId, depth: number) => {
    if (seen.has(id)) return;
    seen.add(id);
    out.push({ pane: panes.get(id)!, depth });
    for (const child of children.get(id) ?? []) visit(child, depth + 1);
  };
  roots.forEach((id) => visit(id, 0));
  // A parent cycle would leave panes out; show them flat rather than lose them.
  ids.forEach((id) => visit(id, 0));
  return out;
}

export function buildTree(
  workspaces: WorkspaceMeta[],
  panes: Map<PaneId, PaneMeta>,
  chatsDir: string | null = null,
): ProjectView[] {
  const projects = new Map<string, ProjectView>();
  workspaces.forEach((ws, index) => {
    const ids = leaves(ws.root).filter((id) => panes.has(id));
    const agents = treeOrder(ids, panes);
    const lead = agents.find((a) => a.pane.id === ws.focus && a.depth === 0)?.pane ?? agents[0]?.pane;
    const chat = !lead?.project && isChatFolder(lead?.cwd, chatsDir);
    const root = lead?.project ?? null;
    const key = chat ? CHATS_KEY : (root ?? "");
    let project = projects.get(key);
    if (!project) {
      project = chat
        ? { key, label: "Chats", title: `Chats without a folder, in ${chatsDir}`, workspaces: [] }
        : {
            key,
            label: root ? basename(root) : "other",
            title: root ?? "Workspaces outside a git repository",
            workspaces: [],
          };
      projects.set(key, project);
    }
    project.workspaces.push({
      ws,
      label: workspaceLabel(ws, index, panes),
      activity: agents.reduce<Activity>((acc, a) => moreUrgent(acc, activity(a.pane)), "exited"),
      agents,
    });
  });
  // Projects keep the daemon's workspace order; "other", then Chats, go last.
  const rank = (p: ProjectView) => (p.key === CHATS_KEY ? 2 : p.key === "" ? 1 : 0);
  return [...projects.values()].sort((a, b) => rank(a) - rank(b));
}

/** The workspace that holds `pane`. */
export function workspaceOf(workspaces: WorkspaceMeta[], pane: PaneId): WorkspaceMeta | undefined {
  return workspaces.find((w) => leaves(w.root).includes(pane));
}

export interface InboxItem {
  pane: PaneMeta;
  ws: WorkspaceMeta;
  wsLabel: string;
}

export function ringTime(pane: PaneMeta): number {
  const at = pane.ring?.at;
  return at ? at.secs_since_epoch * 1000 + at.nanos_since_epoch / 1e6 : 0;
}

/** What a dismissal hides: the pane's state and ring at that moment. A new
 * ring or a state change brings the pane back. */
export interface Dismissal {
  state: PaneMeta["state"];
  ring: number;
}

export function dismissal(pane: PaneMeta): Dismissal {
  return { state: pane.state, ring: ringTime(pane) };
}

function hiddenBy(pane: PaneMeta, d: Dismissal | undefined): boolean {
  if (!d || pane.state !== d.state) return false;
  return pane.ring?.kind !== "attention" || ringTime(pane) === d.ring;
}

/** Agents blocked on you (an attention ring or a needs-input state), newest
 * ring first. */
export function inboxItems(
  projects: ProjectView[],
  dismissed: Map<PaneId, Dismissal> = new Map(),
): InboxItem[] {
  return projects
    .flatMap((project) =>
      project.workspaces.flatMap((w) =>
        w.agents
          .filter((a) => ["needs", "parked"].includes(activity(a.pane)) && !hiddenBy(a.pane, dismissed.get(a.pane.id)))
          .map((a) => ({ pane: a.pane, ws: w.ws, wsLabel: w.label })),
      ),
    )
    .sort((a, b) => ringTime(b.pane) - ringTime(a.pane));
}

/** Unix seconds as a short local time ("Tue 09:01"). */
export function shortTime(seconds: number): string {
  return new Date(seconds * 1000).toLocaleString([], { weekday: "short", hour: "2-digit", minute: "2-digit" });
}

/** What a parked agent waits for: its resume time, or you. */
export function parkedNote(pane: PaneMeta): string {
  const limit = pane.agent?.limit;
  if (!limit) return "";
  if (limit.resume_at) return `parked · resumes ${shortTime(limit.resume_at)}`;
  if (limit.resets_at) return `parked · resets ${shortTime(limit.resets_at)}, resume by hand`;
  return "parked · resume when the limit resets";
}
