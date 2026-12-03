// One xterm.js terminal that follows a single pane: a snapshot first, then
// live output frames, at the PTY's size (whoever owns it).

import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import type { Frame, PaneId } from "./protocol";

interface Position {
  epoch: number;
  offset: number;
}

export interface TermEvents {
  /** Keystrokes for the attached pane. */
  input(pane: PaneId, data: string | Uint8Array): void;
  /** The output had a gap: subscribe again for a fresh snapshot. */
  resync(pane: PaneId): void;
}

export class PaneTerminal {
  readonly term: Terminal;
  private fit = new FitAddon();
  private pane: PaneId | null = null;
  private pending: (Position & { rows: number; cols: number }) | null = null;
  private position: Position | null = null;

  constructor(
    host: HTMLElement,
    private events: TermEvents,
  ) {
    const small = window.matchMedia("(max-width: 720px)").matches;
    this.term = new Terminal({
      fontFamily: 'ui-monospace, "SF Mono", Menlo, "DejaVu Sans Mono", monospace',
      fontSize: small ? 12 : 13,
      scrollback: 5000,
      cursorBlink: true,
      allowProposedApi: false,
      theme: {
        background: "#111112",
        foreground: "#ededed",
        cursor: "#e0b056",
        cursorAccent: "#111112",
        selectionBackground: "#e0b05655",
      },
    });
    this.term.loadAddon(this.fit);
    this.term.open(host);
    this.term.onData((data) => this.pane !== null && this.events.input(this.pane, data));
    this.term.onBinary((data) => {
      if (this.pane === null) return;
      const bytes = Uint8Array.from(data, (c) => c.charCodeAt(0) & 0xff);
      this.events.input(this.pane, bytes);
    });
  }

  get attached(): PaneId | null {
    return this.pane;
  }

  /** Show `pane`; its snapshot arrives after the next subscribe. */
  attach(pane: PaneId | null) {
    this.pane = pane;
    this.pending = null;
    this.position = null;
    this.term.reset();
  }

  /** The cells that fit the container, for `resize_report`. */
  proposed(): { rows: number; cols: number } | null {
    const dims = this.fit.proposeDimensions();
    if (!dims || !Number.isFinite(dims.cols) || !Number.isFinite(dims.rows)) return null;
    return { rows: Math.max(2, dims.rows), cols: Math.max(2, dims.cols) };
  }

  snapshotBegin(pane: PaneId, epoch: number, offset: number, rows: number, cols: number) {
    if (pane === this.pane) this.pending = { epoch, offset, rows, cols };
  }

  frame(frame: Frame, snapshot: boolean) {
    if (frame.pane !== this.pane) return;
    if (snapshot) {
      const pending = this.pending;
      if (!pending || pending.offset !== frame.offset) return;
      this.pending = null;
      this.term.reset();
      this.resizeTo(pending.rows, pending.cols);
      this.term.write(frame.bytes);
      this.position = { epoch: pending.epoch, offset: pending.offset };
      return;
    }
    // Same rules as the TUI's PaneView::apply_output.
    const position = this.position;
    if (!position || this.pending || frame.offset <= position.offset) return;
    const unread = frame.offset - position.offset;
    if (unread > frame.bytes.length) {
      this.position = null;
      this.events.resync(frame.pane);
      return;
    }
    this.term.write(frame.bytes.subarray(frame.bytes.length - unread));
    position.offset = frame.offset;
  }

  /** The PTY changed size: every view follows it, owner or not. */
  size(pane: PaneId, epoch: number, rows: number, cols: number) {
    if (pane !== this.pane || !this.position) return;
    this.resizeTo(rows, cols);
    this.position.epoch = epoch;
  }

  focus() {
    this.term.focus();
  }

  dispose() {
    this.term.dispose();
  }

  private resizeTo(rows: number, cols: number) {
    rows = Math.max(1, rows);
    cols = Math.max(1, cols);
    if (rows !== this.term.rows || cols !== this.term.cols) this.term.resize(cols, rows);
  }
}
