// One xterm.js terminal per visible pane: a snapshot first, then live output
// frames, at the PTY's size (whoever owns it). WebGL on desktops when the
// browser gives us a context; xterm's DOM renderer otherwise, after a context
// loss, and on touch devices (iOS drops WebGL contexts in the background, and
// a phone shows one small pane at a time).

import { Terminal, type ITheme } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { WebglAddon } from "@xterm/addon-webgl";
import type { Frame, PaneId } from "./protocol";

interface Position {
  epoch: number;
  offset: number;
}

export interface TermEvents {
  /** Keystrokes for this pane. */
  input(pane: PaneId, data: string | Uint8Array): void;
  /** The output had a gap: subscribe again for a fresh snapshot. */
  resync(pane: PaneId): void;
}

export type Renderer = "webgl" | "dom";

const dark: ITheme = {
  background: "#111112",
  foreground: "#ededed",
  cursor: "#e0b056",
  cursorAccent: "#111112",
  selectionBackground: "#e0b05655",
};

const light: ITheme = {
  background: "#fbfbfa",
  foreground: "#1d1d1f",
  cursor: "#9a6a12",
  cursorAccent: "#fbfbfa",
  selectionBackground: "#9a6a1240",
  black: "#1d1d1f",
  white: "#8e8e93",
  brightWhite: "#3a3a3c",
  yellow: "#8a6100",
  brightYellow: "#9a6a12",
};

const lightQuery = window.matchMedia("(prefers-color-scheme: light)");

export function termTheme(): ITheme {
  return lightQuery.matches ? light : dark;
}

export class PaneTerminal {
  readonly term: Terminal;
  renderer: Renderer = "dom";
  private fit = new FitAddon();
  private pending: (Position & { rows: number; cols: number }) | null = null;
  private position: Position | null = null;
  private onScheme = () => (this.term.options.theme = termTheme());

  constructor(
    readonly host: HTMLElement,
    readonly pane: PaneId,
    private events: TermEvents,
    fontSize: number,
    webgl = !window.matchMedia("(pointer: coarse)").matches,
  ) {
    this.term = new Terminal({
      fontFamily: 'ui-monospace, "SF Mono", Menlo, "DejaVu Sans Mono", monospace',
      fontSize,
      scrollback: 5000,
      cursorBlink: true,
      allowProposedApi: false,
      theme: termTheme(),
    });
    this.term.loadAddon(this.fit);
    this.term.open(host);
    host.dataset.fontSize = String(fontSize);
    if (webgl) this.loadWebgl();
    else this.host.dataset.renderer = "dom";
    this.term.onData((data) => this.events.input(this.pane, data));
    this.term.onBinary((data) => {
      const bytes = Uint8Array.from(data, (c) => c.charCodeAt(0) & 0xff);
      this.events.input(this.pane, bytes);
    });
    lightQuery.addEventListener("change", this.onScheme);
  }

  private loadWebgl() {
    try {
      const webgl = new WebglAddon();
      webgl.onContextLoss(() => {
        webgl.dispose();
        this.renderer = "dom";
        this.host.dataset.renderer = "dom";
      });
      this.term.loadAddon(webgl);
      this.renderer = "webgl";
    } catch {
      // No WebGL2 context: xterm keeps its DOM renderer.
      this.renderer = "dom";
    }
    this.host.dataset.renderer = this.renderer;
  }

  /** Forget the screen; the snapshot after the next subscribe redraws it. */
  reset() {
    this.pending = null;
    this.position = null;
    this.term.reset();
  }

  /** The cells that fit the container, for `resize_report`. */
  proposed(): { rows: number; cols: number } | null {
    // Hidden (another view is showing): keep the last size.
    if (this.host.clientWidth === 0 || this.host.clientHeight === 0) return null;
    const dims = this.fit.proposeDimensions();
    if (!dims || !Number.isFinite(dims.cols) || !Number.isFinite(dims.rows)) return null;
    return { rows: Math.max(2, dims.rows), cols: Math.max(2, dims.cols) };
  }

  snapshotBegin(epoch: number, offset: number, rows: number, cols: number) {
    this.pending = { epoch, offset, rows, cols };
  }

  frame(frame: Frame, snapshot: boolean) {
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
      this.events.resync(this.pane);
      return;
    }
    this.term.write(frame.bytes.subarray(frame.bytes.length - unread));
    position.offset = frame.offset;
  }

  /** The PTY changed size: every view follows it, owner or not. */
  size(epoch: number, rows: number, cols: number) {
    if (!this.position) return;
    this.resizeTo(rows, cols);
    this.position.epoch = epoch;
  }

  /** An arrow key as the pane's cursor mode expects it, optionally with Ctrl. */
  arrow(dir: "A" | "B" | "C" | "D", ctrl: boolean): string {
    if (ctrl) return `\x1b[1;5${dir}`;
    return this.term.modes.applicationCursorKeysMode ? `\x1bO${dir}` : `\x1b[${dir}`;
  }

  setFontSize(size: number) {
    if (this.term.options.fontSize !== size) this.term.options.fontSize = size;
    this.host.dataset.fontSize = String(size);
  }

  focus() {
    this.term.focus();
  }

  dispose() {
    lightQuery.removeEventListener("change", this.onScheme);
    this.term.dispose();
  }

  private resizeTo(rows: number, cols: number) {
    rows = Math.max(1, rows);
    cols = Math.max(1, cols);
    if (rows !== this.term.rows || cols !== this.term.cols) this.term.resize(cols, rows);
  }
}

/** The terminals on screen, by pane, so connection events find theirs. */
export class Terminals {
  private map = new Map<PaneId, PaneTerminal>();
  /** Called when a terminal comes or goes, or its box changes size. */
  onLayout: () => void = () => {};

  add(term: PaneTerminal) {
    this.map.get(term.pane)?.dispose();
    this.map.set(term.pane, term);
    this.onLayout();
  }

  remove(term: PaneTerminal) {
    if (this.map.get(term.pane) === term) this.map.delete(term.pane);
    term.dispose();
    this.onLayout();
  }

  get(pane: PaneId): PaneTerminal | undefined {
    return this.map.get(pane);
  }

  all(): PaneTerminal[] {
    return [...this.map.values()];
  }
}
