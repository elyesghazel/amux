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
}

export interface WorkspaceMeta {
  id: number;
  name: string | null;
  root: Node;
  focus: PaneId;
}

export type ServerMsg =
  | { t: "welcome"; proto: number; version: string; env: string; client_id: number }
  | { t: "state"; rev: number; workspaces: WorkspaceMeta[]; panes: PaneMeta[] }
  | { t: "snapshot_begin"; pane: PaneId; epoch: number; offset: number; rows: number; cols: number }
  | { t: "size"; pane: PaneId; rows: number; cols: number; epoch: number; owner: number | null }
  | { t: "error"; message: string }
  | { t: "ring"; pane: PaneId; kind: RingKind; title: string; message: string }
  | { t: "reply"; id: number; result: ReplyResult }
  | { t: "spawned"; pane: PaneId; activate: boolean; agent: boolean }
  | { t: "exited"; pane: PaneId; code: number };

export type Command =
  | {
      op: "new_workspace";
      preset: string;
      cwd_from: PaneId | null;
      area: { width: number; height: number };
    }
  | { op: "set_ratio"; ws: number; path: string; ratio: number }
  | { op: "close"; pane: PaneId }
  | { op: "rename"; ws: number; name: string | null };

/** The control requests a browser uses (`proto::Request`), always as the user. */
export type Request =
  | { op: "read"; pane: PaneId; lines?: number }
  | { op: "send"; pane: PaneId; text: string; enter: boolean }
  | { op: "presets" };

/** The `presets` reply. */
export interface Presets {
  presets: { name: string; command: string[] }[];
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
  | { t: "request"; id: number; req: Request };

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
