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

export interface SizeInfo {
  rows: number;
  cols: number;
  /** The client sizing the PTY: null for none, undefined until the daemon says. */
  owner: number | null | undefined;
  /** This window's own client id. */
  me: number | null;
}

// The app palette: inset surface, off-white text, amber cursor; ANSI colours
// follow the state colours (green done, red error, amber needs you, blue working).
const dark: ITheme = {
  background: "#0b0b0c",
  foreground: "#ededed",
  cursor: "#ededed",
  cursorAccent: "#0b0b0c",
  selectionBackground: "#ffffff26",
  black: "#232325",
  red: "#ef6b63",
  green: "#6fbf8e",
  yellow: "#e0b056",
  blue: "#7fa6e0",
  magenta: "#c49be0",
  cyan: "#6fc3c9",
  white: "#a1a1a6",
  brightBlack: "#7d7d84",
  brightRed: "#f58b84",
  brightGreen: "#8fd4a8",
  brightYellow: "#ecc67e",
  brightBlue: "#9dbcea",
  brightMagenta: "#d4b4ea",
  brightCyan: "#8fd6db",
  brightWhite: "#ededed",
};

const light: ITheme = {
  background: "#f7f7f8",
  foreground: "#171717",
  cursor: "#171717",
  cursorAccent: "#f7f7f8",
  selectionBackground: "#0000001f",
  black: "#171717",
  red: "#c4281f",
  green: "#1e7a44",
  yellow: "#a46a00",
  blue: "#2f62b8",
  magenta: "#8a3fb0",
  cyan: "#0f7a80",
  white: "#737373",
  brightBlack: "#525252",
  brightRed: "#a8221a",
  brightGreen: "#18663a",
  brightYellow: "#8a5900",
  brightBlue: "#28539c",
  brightMagenta: "#733494",
  brightCyan: "#0c666b",
  brightWhite: "#3a3a3c",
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
  private owner: number | null | undefined;
  /** Called when the PTY's size or its owner changes. */
  onInfo: (info: SizeInfo) => void = () => {};
  me: number | null = null;
  private onScheme = () => (this.term.options.theme = termTheme());

  constructor(
    readonly host: HTMLElement,
    readonly pane: PaneId,
    private events: TermEvents,
    fontSize: number,
    webgl = !window.matchMedia("(pointer: coarse)").matches,
  ) {
    this.term = new Terminal({
      fontFamily: '"JetBrains Mono", ui-monospace, "SF Mono", Menlo, "DejaVu Sans Mono", monospace',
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
    this.owner = undefined;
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
      this.report();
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
  size(epoch: number, rows: number, cols: number, owner: number | null) {
    if (!this.position) return;
    this.resizeTo(rows, cols);
    this.position.epoch = epoch;
    this.owner = owner;
    this.report();
  }

  private report() {
    this.onInfo({ rows: this.term.rows, cols: this.term.cols, owner: this.owner, me: this.me });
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

  /** This window's client id, from the daemon's welcome. */
  me: number | null = null;

  add(term: PaneTerminal) {
    term.me = this.me;
    this.map.get(term.pane)?.dispose();
    this.map.set(term.pane, term);
    this.onLayout();
  }

  remove(term: PaneTerminal) {
    if (this.map.get(term.pane) === term) this.map.delete(term.pane);
    term.dispose();
    this.onLayout();
  }

  setMe(me: number) {
    this.me = me;
    for (const term of this.map.values()) term.me = me;
  }

  get(pane: PaneId): PaneTerminal | undefined {
    return this.map.get(pane);
  }

  all(): PaneTerminal[] {
    return [...this.map.values()];
  }
}
