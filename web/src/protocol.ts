// The daemon's wire protocol (docs/v2-daemon.md, src/proto.rs): JSON text
// frames tagged with `t`, PTY bytes in binary frames
// `[u8 kind][u32 pane][u64 offset][bytes]`, big endian.

export const PROTOCOL_VERSION = 2;

export const OUTPUT = 0;
export const SNAPSHOT = 1;
export const INPUT = 2;
const HEADER_LEN = 13;

export type PaneId = number;

/** Horizontal: side by side (a | b). Vertical: stacked (a over b). */
export type Split = "Horizontal" | "Vertical";

export type Node = { Leaf: PaneId } | { Split: { split: Split; ratio: number; a: Node; b: Node } };

export type RingKind = "attention" | "done";
export type AgentState = "starting" | "working" | "done" | "needs_input" | "exited";

export interface Ring {
  kind: RingKind;
  message: string;
  /** serde's SystemTime. */
  at?: { secs_since_epoch: number; nanos_since_epoch: number };
}

export interface PaneMeta {
  id: PaneId;
  title: string;
  name: string | null;
  cwd: string | null;
  branch: string | null;
  /** Git repository root; absent outside a repository or from older daemons. */
  project?: string | null;
  fg: string;
  ring: Ring | null;
  working: boolean;
  exited: number | null;
  last_message: string | null;
  parent: PaneId | null;
  state: AgentState;
  size: [number, number];
  /** Set for structured agent panes (a chat, not a terminal). */
  agent?: AgentMeta | null;
}

/** A tool call an agent waits on you for. Every string is the agent's:
 * untrusted, render as text only. */
export interface PendingPermission {
  request_id: string;
  tool_use_id: string | null;
  tool_name: string;
  description: string | null;
  input: unknown;
  blocked_path: string | null;
  suggestions: unknown[];
  event: number;
  /** Counts the agent's requests from 1; the terminal view answers by it. */
  number?: number;
  /** `input` here is clipped; the `permission` event has it whole. */
  truncated?: boolean;
  /** A one-line summary can hide part of the input: allow only from a view
   * that shows all of it (the daemon refuses otherwise). */
  needs_review?: boolean;
}

export interface AgentMeta {
  /** Set on a mentioned profile's session (#34). */
  profile?: { handle: string; name: string; avatar?: string | null } | null;
  id: string;
  provider: string;
  session_id?: string;
  model?: string;
  /** The model picked for it (#77); `model` is what it reports running. */
  picked_model?: string;
  /** Reasoning effort picked for it (#77); absent: the default. */
  effort?: string;
  permission_mode: string;
  last_event: number;
  /** Runs without its folder's project settings: the folder is not trusted in perch. */
  untrusted?: boolean;
  busy: boolean;
  running: boolean;
  pending: PendingPermission[];
  /** The provider stopped at a usage limit; `agent_handoff` continues elsewhere. */
  limit?: AgentLimit;
  /** Providers this thread ran on before; switching back resumes their session. */
  parked?: string[];
  /** Context, tokens, cost and run time, as far as they are known. */
  meters?: AgentMeters;
  /** The agent's newest todo list (#46), its own text: show it as text only. */
  plan?: AgentPlan;
  /** Prompts waiting for the running turn to end, next first (#80). */
  queue?: QueuedPrompt[];
  /** The user stopped a turn: the queue waits until a prompt is added or sent. */
  queue_held?: boolean;
  /** Context use in percent from which the pane offers "Continue in new thread" (#57). */
  continue_at?: number;
  /** The handoff brief asked for with `agent_brief`. */
  brief?: AgentBrief;
  /** The thread this one was continued in. */
  continued_to?: AgentLink;
  /** The thread this one continues. */
  continued_from?: AgentLink;
  /** Put aside until the next prompt or a restore: listed under Settled. */
  settled?: boolean;
  /** Out of the layout until restored (#32): listed under Archived. */
  archived?: boolean;
  /** Never archived automatically. */
  pinned?: boolean;
  memory_notice?: MemoryNotice;
}

/** A prompt waiting in an agent's queue (#80). */
export interface QueuedPrompt {
  id: number;
  text: string;
}

/** `item` is a queued prompt's id; `id` belongs to the request. */
export type QueueAction =
  | { action: "add"; text: string }
  | { action: "edit"; item: number; text: string }
  | { action: "remove"; item: number }
  | { action: "move"; item: number; to: number }
  | { action: "send"; item: number };

export type MemoryMode = "off" | "ask" | "automatic";

export type MemoryNotice =
  | { state: "offer"; id: string; text: string }
  | { state: "saved"; id: string };

export type MemoryAction =
  | { action: "list" }
  | { action: "set_mode"; mode: MemoryMode; expect: MemoryMode }
  | { action: "save" | "dismiss" | "undo"; pane: PaneId; id: string }
  | { action: "edit"; id: string; rev: number; text: string }
  | { action: "delete"; id: string; rev: number };

export type ThreadAction = "settle" | "archive" | "restore" | "pin" | "unpin";

/** A handoff brief (#57). The text is the agent's, untrusted: show it as text
 * and never send it without the person pressing Send. */
export interface AgentBrief {
  state: "waiting" | "writing" | "ready";
  since_ms: number;
  text?: string;
  /** The id of the `brief` event, once ready. */
  event?: number;
}

/** The other end of a "continued in" / "continued from" link, by agent id. */
export interface AgentLink {
  agent: string;
  provider: string;
  title: string;
}

export interface AgentCompaction {
  /** The id of the newest `compaction` event. */
  event: number;
  count: number;
  /** "auto" or "manual", when the provider says. */
  trigger?: string;
  pre_tokens?: number;
  post_tokens?: number;
}

export type AgentPlanStatus = "pending" | "in_progress" | "completed";

export interface AgentPlanItem {
  text: string;
  /** Claude's present-tense form, for the item in progress. */
  active?: string;
  status: AgentPlanStatus;
}

/** The todo list an agent keeps (#46): Claude's TodoWrite, Codex's plan. */
export interface AgentPlan {
  items: AgentPlanItem[];
  /** Codex's note on why the plan changed. */
  explanation?: string;
  /** Who wrote it; after a handoff it may be the previous provider. */
  provider: string;
  updated_ms: number;
}

/** What an agent has used. Everything but the run times is the provider's own
 * report; a field it didn't report is absent. */
export interface AgentMeters {
  context_tokens?: number;
  context_window?: number;
  /** The context size at which the provider compacts on its own. */
  compact_at?: number;
  /** Tokens the provider session used in total. */
  total_tokens?: number;
  /** The newest compaction of the current provider session. */
  compaction?: AgentCompaction;
  /** The newest session cost, and the provider that reported it. */
  cost?: { micro_usd: number; provider: string };
  /** Time in finished turns, measured by the daemon. */
  run_ms: number;
  last_turn_ms?: number;
  /** When the running turn started (Unix ms). */
  turn_started_ms?: number;
}

export interface AgentLimit {
  provider: string;
  /** The id of the `limit` event. */
  event: number;
  reason: string;
  /** Unix seconds, when the provider said. */
  resets_at?: number;
  /** Unix seconds: when perch resumes the parked session by itself. */
  resume_at?: number;
}

/** One structured agent event; `kind` picks the other fields. */
export interface AgentEvent {
  id: number;
  ts: number;
  kind: string;
  [field: string]: unknown;
}

export interface WorkspaceMeta {
  id: number;
  name: string | null;
  root: Node;
  focus: PaneId;
  /** The git worktree perch created for this workspace (#40). */
  worktree?: WorktreeMeta;
}

export interface WorktreeMeta {
  path: string;
  branch: string;
  /** The main repository's working tree. */
  repo: string;
  /** The commit it branched from. */
  base: string;
}

export interface WorktreeSpec {
  branch: string;
  base?: string;
  path?: string;
}

export type ServerMsg =
  | {
      t: "welcome";
      proto: number;
      version: string;
      env: string;
      client_id: number;
      features?: string[];
      /** Where No folder chats live (#111); older daemons leave it out. */
      chats_dir?: string;
    }
  | { t: "state"; rev: number; workspaces: WorkspaceMeta[]; panes: PaneMeta[]; usage?: ProviderUsage[]; clients?: number }
  | { t: "snapshot_begin"; pane: PaneId; epoch: number; offset: number; rows: number; cols: number }
  | { t: "size"; pane: PaneId; rows: number; cols: number; epoch: number; owner: number | null }
  | { t: "error"; message: string }
  | { t: "ring"; pane: PaneId; kind: RingKind; title: string; message: string }
  | { t: "reply"; id: number; result: ReplyResult }
  | { t: "spawned"; pane: PaneId; activate: boolean; agent: boolean }
  | { t: "exited"; pane: PaneId; code: number }
  | { t: "agent_events"; pane: PaneId; agent: string; reset: boolean; events: AgentEvent[] }
  /** `agent_subscribe` was refused for these panes: not subscribed. */
  | { t: "agent_refused"; panes: PaneId[]; message: string }
  | { t: "schedules"; schedules: ScheduleMeta[] }
  | { t: "watchers"; watchers: WatcherMeta[] };

/** `proto::ProviderUsage`: where one account's plan stands, by its provider's own report (#65). */
export interface ProviderUsage {
  provider: string;
  /** The daemon's id of the account, valid while it runs. */
  account: string;
  /** The preset of the agent that reported last. */
  label: string;
  /** The agent panes on this account. */
  agents: PaneId[];
  windows: UsageWindow[];
  /** Free limit resets that can be spent; absent when not reported. */
  resets?: number;
  /** The newest attempt to spend one. */
  reset?: { state: "pending" | "done" | "failed"; message: string };
  updated_at: number;
}

export interface UsageWindow {
  kind: "five_hour" | "weekly" | "other";
  /** Percent, 0 to 100. */
  used: number;
  /** Unix seconds. */
  resets_at?: number;
}

export type Command =
  | {
      op: "new_workspace";
      preset: string;
      cwd_from: PaneId | null;
      area: { width: number; height: number };
      worktree?: WorktreeSpec;
    }
  | { op: "close_workspace"; ws: number; remove_worktree?: boolean; force?: boolean }
  | { op: "set_ratio"; ws: number; path: string; ratio: number }
  | { op: "split"; pane: PaneId; preset: string; split: "Horizontal" | "Vertical"; rows: number; cols: number }
  | { op: "close"; pane: PaneId }
  | { op: "rename"; ws: number; name: string | null }
  | {
      op: "new_agent";
      provider?: string;
      preset?: string;
      /** Start in this folder instead of the focused pane's. */
      cwd?: string;
      /** No folder (#111): start in a new empty folder under the chats dir,
       * named after `title` or the prompt's first line. Never with a cwd. */
      chat?: { title?: string };
      cwd_from: PaneId | null;
      prompt?: string;
      area: { width: number; height: number };
      /** Start in this mode instead of the preset's; Bypass needs `confirm_bypass`. */
      permission_mode?: string;
      confirm_bypass?: boolean;
      /** Model for the new agent (checked by the daemon). */
      model?: string;
      /** Reasoning effort, one of the provider's levels (#77). */
      effort?: string;
      /** Continue this agent pane's thread with its ready brief (#57). */
      continue_from?: PaneId;
    }
  | { op: "agent_brief"; pane: PaneId }
  | { op: "agent_fork"; pane: PaneId; agent: string; event: number; replacement?: string }
  | { op: "agent_set_mode"; pane: PaneId; mode: string; confirm_bypass?: boolean }
  /** Switch model and effort from the next turn on (#77); null: the default. */
  | { op: "agent_set_model"; pane: PaneId; model: string | null; effort: string | null }
  | { op: "agent_prompt"; pane: PaneId; text: string }
  | { op: "agent_interrupt"; pane: PaneId }
  | ({ op: "agent_queue"; pane: PaneId } & QueueAction)
  | { op: "trust_folder"; pane: PaneId }
  | { op: "agent_handoff"; pane: PaneId; provider: string }
  | { op: "agent_resume"; pane: PaneId }
  /** Settle, archive, restore or pin the thread `agent` in `pane` (#32). */
  | { op: "agent_thread"; pane: PaneId; agent: string; action: ThreadAction }
  /** Spend a free limit reset (#65); `expect` is the count the person saw. */
  | { op: "usage_reset"; provider: string; account: string; expect: number }
  /** Open a terminal pane running the sign-in of an agent CLI or Tailscale (#35). */
  /** A provider, Tailscale, or one agent preset (an account, #76). */
  | { op: "setup_sign_in"; target: string; area: { width: number; height: number } }
  | {
      op: "agent_answer";
      pane: PaneId;
      request_id: string;
      tool_use_id?: string;
      decision: AgentDecision;
      suggestion?: number;
      message?: string;
      /** This client showed the whole input; needed to allow a `needs_review` request. */
      full_view?: boolean;
    };

export type AgentDecision = "allow" | "deny" | "always";

/** The control requests a browser uses (`proto::Request`), always as the user. */
export type Request =
  | { op: "chat_to_workspace"; path: string; dest: string; check?: boolean }
  | { op: "read"; pane: PaneId; lines?: number }
  | { op: "send"; pane: PaneId; text: string; enter: boolean }
  | { op: "presets" }
  | { op: "schedule_save"; schedule: ScheduleSpec }
  | { op: "schedule_delete"; id: number; rev?: number }
  | { op: "schedule_run"; id: number; rev?: number }
  | { op: "schedule_get"; id: number }
  | { op: "schedule_enable"; id: number; enabled: boolean; rev: number }
  | { op: "watcher_get"; id: number }
  | { op: "watcher_item_get"; item: number }
  | { op: "watcher_save"; watcher: WatcherSpec; new_secret?: boolean }
  | { op: "watcher_enable"; id: number; enabled: boolean; rev: number }
  | { op: "watcher_delete"; id: number; rev: number }
  | { op: "watcher_poll"; id: number }
  | { op: "watcher_decide"; item: number; status: "pending" | "review"; approve: boolean }
  | { op: "watcher_draft"; text: string; cwd?: string }
  | { op: "worktree_info"; pane: PaneId }
  | { op: "workspace_diff"; ws: number }
  | { op: "diff_hunk"; ws: number; path: string; action: "stage" | "unstage" | "revert" | "stage_file"; hunk: string }
  | { op: "diff_comment"; ws: number; path: string; text: string; line?: number; quote?: string; pane?: PaneId }
  | { op: "workspace_git"; ws: number }
  | { op: "workspace_commit"; ws: number; message: string; all?: boolean }
  | { op: "workspace_push"; ws: number; lease?: string; dropping?: number }
  | { op: "workspace_pr"; ws: number }
  | { op: "workspace_pr_create"; ws: number; title: string; body?: string; base?: string; draft?: boolean }
  | { op: "pane_ports"; pane: PaneId }
  | { op: "agent_commands"; pane: PaneId }
  | { op: "agent_files"; pane: PaneId; query: string }
  | { op: "remote_status" }
  | { op: "remote_set"; enabled: boolean; method?: RemoteMethod; public_url?: string }
  | { op: "setup_status" }
  | { op: "providers" }
  | ({ op: "provider_set"; preset: string } & ProviderChange)
  | { op: "provider_account_add"; from: string; name: string }
  | { op: "dictation_setup" }
  | { op: "dictation_install"; model: string; confirm?: string }
  | { op: "dictation_cancel" }
  | { op: "dictation_remove"; model: string }
  | { op: "mcp" }
  | ({ op: "mcp_set"; name: string } & McpChange)
  | { op: "mcp_remove"; name: string }
  | { op: "skill_set"; name: string; hidden: boolean }
  | { op: "provider_suggest" }
  | {
      op: "provider_install";
      package: string;
      runtime?: string;
      model?: string;
      base_url?: string;
      confirm?: string;
    }
  | { op: "setup_defaults"; preset: string; model?: string; mode?: string }
  | { op: "notify_status" }
  | { op: "push_subscribe"; endpoint: string; p256dh: string; auth: string }
  | { op: "push_unsubscribe"; endpoint: string }
  | { op: "ntfy_set"; url: string | null; token?: string | null }
  | { op: "notify_test" }
  | { op: "pair"; label?: string; scope: "full" | "view" }
  | { op: "revoke"; device: string }
  | ({ op: "search" } & SearchQuery)
  | ({ op: "memory" } & MemoryAction)
  | { op: "profiles" }
  | { op: "room_say"; thread: PaneId; handles: string[]; text: string };

export type WatcherSource =
  | { type: "github_issues" | "github_review_comments" | "github_ci"; repo: string }
  | { type: "mail"; dir: string }
  | { type: "webhook" }
  | { type: "mcp" }
  | { type: "schedule"; cron: string }
  | { type: "files"; dir: string; pattern?: string };

export interface WatcherSpec {
  id?: number;
  rev: number;
  name: string;
  source: WatcherSource;
  filter: { authors: string[]; labels: string[]; contains?: string };
  action: { preset: string; cwd: string; prompt: string; worktree: boolean };
  gate: "ask" | "auto";
  limits: { max_concurrent: number; max_minutes: number; max_subagents: number; max_cost_cents?: number };
  result: { kind: "none" | "notify" | "comment" | "pr"; review: boolean };
  enabled: boolean;
  interval_secs?: number;
}

export interface WatcherItem {
  id: number;
  status: "pending" | "queued" | "starting" | "running" | "needs_you" | "finishing" |
    "review" | "publishing" | "done" | "failed" | "rejected";
  title: string;
  author?: string;
  url?: string;
  prompt: string;
  created_ms: number;
  reason?: string;
  pane?: PaneId;
  branch?: string;
  summary?: string;
  commit?: string;
  result_url?: string;
}

export interface WatcherMeta extends WatcherSpec {
  id: number;
  prompt_clipped?: boolean;
  last_poll?: number;
  error?: string;
  ignored: number;
  last_ignored?: string;
  items: WatcherItem[];
}

/** A schedule as created or edited (#26): an agent preset, a prompt and a
 * folder, on a five-field cron expression in the daemon's local time. */
export interface ScheduleSpec {
  id?: number;
  name: string;
  cron: string;
  preset: string;
  prompt: string;
  cwd: string;
  enabled: boolean;
  /** The daemon bumps it on every change; edits carry the one they started
   * from, and a stale one is refused. */
  rev?: number;
}

export type RunStatus = "running" | "needs_you" | "done" | "failed" | "limit" | "skipped";

export interface RunMeta {
  id: number;
  schedule: number;
  scheduled_ms: number;
  started_ms: number;
  ended_ms?: number;
  status: RunStatus;
  manual?: boolean;
  reason?: string;
  agent?: string;
  /** The run's pane, while it is open. */
  pane?: PaneId;
  /** The agent's last message (agent output: untrusted). */
  summary?: string;
}

export interface ScheduleMeta extends ScheduleSpec {
  id: number;
  /** Unix ms. */
  next_run?: number;
  /** `prompt` is cut short; `schedule_get` has the whole one. */
  prompt_clipped?: boolean;
  /** Newest first. */
  runs: RunMeta[];
}

/** The `worktree_info` reply: the pane's repository and its trust in perch. */
export interface WorktreeInfo {
  ok: boolean;
  repo?: string;
  trusted?: boolean;
}

/** A TCP port a process started in a pane listens on (#47). */
export interface ForwardedPort {
  port: number;
  /** The listening process's name; untrusted text. */
  name: string;
}

/** A `pane_ports` reply: the preview of port P is `${base}${P}/` on the
 * daemon's origin. */
export type PanePortsReply = { ok: true; base: string | null; ports: ForwardedPort[] } | { ok: false; error: string };

/** Why closing a workspace with `remove_worktree` was refused. `workLoss`:
 * removing would lose work, so forcing it can be offered. */
export interface CloseRefusal {
  error: string;
  workLoss: boolean;
}

/** `proto::SearchReq`: full-text search over stored agent events. */
export interface SearchQuery {
  query: string;
  /** "words" (default): the text as plain words; "fts": SQLite FTS5 syntax. */
  mode?: "words" | "fts";
  provider?: string;
  agent?: string;
  pane?: PaneId;
  /** A workspace id or name. */
  workspace?: string;
  /** Unix milliseconds, inclusive / exclusive. */
  since?: number;
  until?: number;
  /** `next` of the previous page. */
  cursor?: string;
  limit?: number;
}

/** One search result. Every string except `marks` is the agent's or the
 * user's: untrusted, render as text only. */
export interface SearchHit {
  agent: string;
  label: string;
  provider: string;
  kind: string;
  event: number;
  ts: number;
  cwd: string | null;
  /** The agent's pane is gone. */
  closed: boolean;
  pane: PaneId | null;
  workspace: { id: number; name: string } | null;
  /** The thread is archived: `pane` is set, but in no workspace until restored. */
  archived?: boolean;
  snippet: string;
  /** [start, end) UTF-16 offsets of the matches in `snippet`. */
  marks: [number, number][];
}

/** The `search` reply. */
export interface SearchReply {
  ok: boolean;
  results: SearchHit[];
  next: string | null;
}

/** The `presets` reply. */
export interface Presets {
  presets: {
    name: string;
    command: string[];
    agent?: string | null;
    model?: string | null;
    permission_mode?: string | null;
  }[];
  default: string;
}

/** serde's `Result<Value, String>`. */
export type ReplyResult = { Ok: unknown } | { Err: string };

export type ClientMsg =
  | { t: "hello"; proto: number; kind: string; name: string }
  | { t: "subscribe"; panes: { id: PaneId }[] }
  | { t: "unsubscribe"; panes: PaneId[] }
  | {
      t: "resize_report";
      ws: number;
      area: { width: number; height: number };
      panes: { id: PaneId; rows: number; cols: number }[];
    }
  | { t: "focus"; pane: PaneId; window_focused: boolean }
  | { t: "ack_ring"; pane: PaneId; dismiss?: boolean }
  | ({ t: "cmd"; id: number } & Command)
  | { t: "request"; id: number; req: Request }
  | { t: "agent_subscribe"; panes: { id: PaneId; agent?: string; after?: number }[] }
  | { t: "agent_unsubscribe"; panes: PaneId[] }
  | { t: "schedule_subscribe" }
  | { t: "watcher_subscribe" };

export interface Frame {
  kind: number;
  pane: PaneId;
  /** Exclusive end of these PTY bytes. Offsets stay far below 2^53. */
  offset: number;
  bytes: Uint8Array;
}

export function decodeFrame(data: ArrayBuffer): Frame | null {
  if (data.byteLength < HEADER_LEN) return null;
  const view = new DataView(data);
  return {
    kind: view.getUint8(0),
    pane: view.getUint32(1),
    offset: Number(view.getBigUint64(5)),
    bytes: new Uint8Array(data, HEADER_LEN),
  };
}

const encoder = new TextEncoder();

export function inputFrame(pane: PaneId, data: string | Uint8Array): ArrayBuffer {
  const bytes = typeof data === "string" ? encoder.encode(data) : data;
  const frame = new ArrayBuffer(HEADER_LEN + bytes.length);
  const view = new DataView(frame);
  view.setUint8(0, INPUT);
  view.setUint32(1, pane);
  view.setBigUint64(5, 0n);
  new Uint8Array(frame, HEADER_LEN).set(bytes);
  return frame;
}

/** Panes of a layout tree, left to right. */
export function leaves(node: Node, out: PaneId[] = []): PaneId[] {
  if ("Leaf" in node) out.push(node.Leaf);
  else {
    leaves(node.Split.a, out);
    leaves(node.Split.b, out);
  }
  return out;
}

/** How other devices reach the loopback listener (#64). */
export type RemoteMethod = "tailscale" | "loopback";

export interface PairedDevice {
  id: string;
  label: string;
  scope: "full" | "view";
  created: number;
  last_used: number | null;
}

/** `remote_status` and `remote_set` replies. */
export interface RemoteStatus {
  ok: true;
  enabled: boolean;
  /** Off, but still reachable through what perch did not set up. */
  still_reachable: string[];
  method: RemoteMethod | null;
  listening: boolean;
  listen: string | null;
  url: string | null;
  tailscale: { found: boolean; error?: string };
  can_control: boolean;
  control_error: string | null;
  this_device: string | null;
  devices: PairedDevice[];
}

/** A `pair` reply: a single-use code and its QR modules. */
export interface PairCode {
  ok: true;
  code: string;
  url: string;
  pair_url: string;
  scope: "full" | "view";
  expires_in: number;
  qr: { size: number; modules: string } | null;
}

/** `setup_status` (#35): the agent CLIs and Tailscale on the daemon's machine. */
export interface SetupProvider {
  id: "claude" | "codex";
  name: string;
  preset: string | null;
  installed: boolean;
  version: string | null;
  signed_in: boolean | null;
  plan: string | null;
  error: string | null;
}

export interface SetupStatus {
  ok: true;
  providers: SetupProvider[];
  tailscale: { installed: boolean; version: string | null; state: string | null; error: string | null } | null;
}

/** `mcp` (#84): one MCP server. Env and header values never come back. */
export interface McpServerCard {
  name: string;
  kind: "command" | "url";
  command: string[];
  url: string | null;
  env: string[];
  headers: string[];
  projects: string[];
  enabled: boolean;
}

export interface McpSkill {
  name: string;
  hidden: boolean;
}

/** What `mcp_set` changes; a field left out stays as it is. */
export interface McpChange {
  command?: string[];
  url?: string;
  projects?: string[];
  enabled?: boolean;
  env_set?: Record<string, string>;
  env_remove?: string[];
  header_set?: Record<string, string>;
  header_remove?: string[];
}

/** `providers` (#76): one card per agent preset. Env values never come back. */
export interface ProviderCard {
  preset: string;
  provider: string;
  name: string | null;
  enabled: boolean;
  default: boolean;
  program: string | null;
  args: string[];
  /** Names of the variables set; their values are write-only. */
  env: string[];
  model: string | null;
  models: string[];
  permission_mode: string | null;
  own_account: boolean;
  installed: boolean | null;
  version: string | null;
  signed_in: boolean | null;
  plan: string | null;
  error: string | null;
}

/** `provider_suggest` (#79): local runtimes and vetted packages. */
export interface ProviderSuggest {
  ok: true;
  runtimes: { id: string; name: string; base_url: string; models: string[]; local: boolean }[];
  packages: ProviderPackage[];
  clis: Record<string, boolean>;
}

export interface ProviderPackage {
  package: string;
  name: string;
  version: string;
  url: string;
  sha256: string;
  installed: { version: string; sha256: string } | null;
  suggested: boolean;
  runtime: string | null;
  model: string | null;
  reason: string;
}

/** The daemon's install plan (#79), shown before anything runs. */
export interface InstallPlan {
  artifact: { package: string; name: string; version: string; url: string; sha256: string };
  folder: string;
  program: string;
  commands: string[][];
  preset: string;
  preset_command: string[];
  agent_config: [string, unknown] | null;
  notes: string[];
}

export interface ProviderChange {
  enabled?: boolean;
  program?: string;
  args?: string[];
  /** "" clears it. */
  model?: string;
  models?: string[];
  env_set?: Record<string, string>;
  env_remove?: string[];
}

/** `notify_status` (#35): Web Push key and subscriptions, optional ntfy. */
export interface NotifyStatus {
  ok: true;
  push: { key: string; subscriptions: number };
  ntfy: { url: string | null; token: boolean };
}
