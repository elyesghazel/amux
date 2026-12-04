// The default keymap of the web and desktop clients (#111). One table lists
// every app shortcut; the browser variants cover keys a browser tab never gets
// (Ctrl+N, Ctrl+W, Ctrl+Shift+N/T, Ctrl+1..9). #87 builds rebinding on it.

export type Action =
  | "new-task"
  | "new-chat"
  | "palette"
  | "settings"
  | "toggle-sidebar"
  | "overview"
  | "inbox"
  | "next-needs-you"
  | "prev-thread"
  | "next-thread"
  | "workspace"
  | "focus-composer"
  | "model-picker"
  | "diff"
  | "find"
  | "search"
  | "split"
  | "close"
  | "reopen"
  | "shortcuts";

/** Where the client runs: the desktop app, an installed PWA or a browser tab. */
export type Host = "desktop" | "pwa" | "browser";

export interface Chord {
  /** Ctrl, or Cmd on macOS. */
  mod?: boolean;
  shift?: boolean;
  alt?: boolean;
  /** Lower-case key name: a letter, a digit, "/", "\\", ",", "arrowup". */
  key: string;
}

export interface Binding {
  action: Action;
  label: string;
  keys: Chord;
  /** The chord a browser tab uses because it never receives `keys`. */
  browser?: Chord;
  /** Fires while the terminal has focus (the terminal keeps every other key). */
  inTerminal?: boolean;
  /** Fires while a dialog is open. */
  inModal?: boolean;
}

const digit = (n: number): Chord => ({ mod: true, key: String(n) });

export const KEYMAP: readonly Binding[] = [
  { action: "new-task", label: "New task", keys: { mod: true, key: "n" }, browser: { alt: true, key: "n" } },
  {
    action: "new-chat",
    label: "New chat with no folder",
    keys: { mod: true, shift: true, key: "n" },
    browser: { alt: true, shift: true, key: "n" },
  },
  { action: "palette", label: "Command palette", keys: { mod: true, key: "k" }, inTerminal: true, inModal: true },
  { action: "settings", label: "Settings", keys: { mod: true, key: "," }, inTerminal: true, inModal: true },
  { action: "toggle-sidebar", label: "Toggle sidebar", keys: { mod: true, key: "b" } },
  { action: "overview", label: "Overview", keys: { mod: true, shift: true, key: "o" } },
  { action: "inbox", label: "Inbox", keys: { mod: true, key: "i" } },
  { action: "next-needs-you", label: "Next agent that needs you", keys: { mod: true, key: "j" } },
  { action: "prev-thread", label: "Previous thread", keys: { alt: true, key: "arrowup" } },
  { action: "next-thread", label: "Next thread", keys: { alt: true, key: "arrowdown" } },
  { action: "workspace", label: "Workspace 1-9", keys: digit(1), browser: { alt: true, key: "1" } },
  { action: "focus-composer", label: "Focus the composer", keys: { mod: true, key: "l" } },
  { action: "model-picker", label: "Model and effort", keys: { mod: true, shift: true, key: "m" } },
  { action: "diff", label: "Diff panel", keys: { mod: true, shift: true, key: "e" } },
  { action: "find", label: "Find in the thread", keys: { mod: true, key: "f" } },
  { action: "search", label: "Search all agent history", keys: { mod: true, shift: true, key: "f" } },
  { action: "split", label: "Split: new pane next to this one", keys: { mod: true, key: "\\" } },
  {
    action: "close",
    label: "Close the view (the agent keeps running)",
    keys: { mod: true, key: "w" },
    browser: { alt: true, key: "w" },
  },
  {
    action: "reopen",
    label: "Reopen the last closed view",
    keys: { mod: true, shift: true, key: "t" },
    browser: { alt: true, shift: true, key: "t" },
  },
  { action: "shortcuts", label: "Keyboard shortcuts", keys: { mod: true, key: "/" }, inTerminal: true, inModal: true },
];

/** Keys handled by the composer and the agent view, listed in the overlay only. */
export const FIXED_KEYS: readonly { label: string; keys: string }[] = [
  { label: "Send", keys: "Enter / Ctrl+Enter" },
  { label: "Stop the running turn, close popovers", keys: "Esc" },
  { label: "Cycle permission mode", keys: "Shift+Tab" },
];

/** Keys a browser tab keeps for itself; the PWA window gets the rest. */
function reserved(chord: Chord, host: Host): boolean {
  if (host === "desktop" || !chord.mod) return false;
  // Ctrl+W closes even an installed app window; Ctrl+N/T/Shift+T/Shift+N and
  // Ctrl+1..9 are taken in a tab only.
  if (chord.key === "w") return true;
  if (host === "pwa") return false;
  return chord.key === "n" || chord.key === "t" || /^[1-9]$/.test(chord.key);
}

/** The chords that trigger a binding where the client runs. */
export function chordsFor(binding: Binding, host: Host): Chord[] {
  if (!binding.browser || host === "desktop") return [binding.keys];
  if (reserved(binding.keys, host)) return [binding.browser];
  return [binding.keys, binding.browser];
}

/** The chord shown next to a command: the one that works here. */
export function shownChord(binding: Binding, host: Host): Chord {
  return chordsFor(binding, host)[0];
}

export function chordLabel(chord: Chord, mac: boolean): string {
  const parts: string[] = [];
  if (chord.mod) parts.push(mac ? "Cmd" : "Ctrl");
  if (chord.alt) parts.push(mac ? "Option" : "Alt");
  if (chord.shift) parts.push("Shift");
  parts.push(KEY_NAMES[chord.key] ?? chord.key.toUpperCase());
  return parts.join("+");
}

const KEY_NAMES: Record<string, string> = {
  arrowup: "Up",
  arrowdown: "Down",
  "\\": "\\",
  "/": "/",
  ",": ",",
};

/** The label of an action's chord here; workspaces read "Ctrl+1..9". */
export function shortcutLabel(action: Action, host: Host, mac: boolean): string {
  const binding = KEYMAP.find((b) => b.action === action);
  if (!binding) return "";
  const label = chordLabel(shownChord(binding, host), mac);
  return action === "workspace" ? `${label}..9` : label;
}

export type KeyEventLike = Pick<
  KeyboardEvent,
  "key" | "code" | "ctrlKey" | "metaKey" | "altKey" | "shiftKey" | "isComposing" | "getModifierState"
> & { keyCode?: number };

const CODE_KEYS: Record<string, string> = {
  Slash: "/",
  Backslash: "\\",
  IntlBackslash: "\\",
  Comma: ",",
  ArrowUp: "arrowup",
  ArrowDown: "arrowdown",
};

/** The key a chord names. Option on macOS and non-Latin layouts change
 * `event.key`, so those fall back to the physical key. */
export function eventKey(event: KeyEventLike): string {
  const key = event.key.toLowerCase();
  const plain = key.length > 1 || (key.charCodeAt(0) < 0x80 && /[a-z0-9/\\,]/.test(key));
  if (plain && !(event.altKey && key.length === 1)) return key;
  const code = event.code;
  if (/^Key[A-Z]$/.test(code)) return code.slice(3).toLowerCase();
  if (/^Digit[0-9]$/.test(code)) return code.slice(5);
  return CODE_KEYS[code] ?? key;
}

function matches(chord: Chord, event: KeyEventLike, key: string, mac: boolean): boolean {
  const mod = mac ? event.metaKey && !event.ctrlKey : event.ctrlKey && !event.metaKey;
  const noMod = !event.ctrlKey && !event.metaKey;
  if (chord.mod ? !mod : !noMod) return false;
  if (!!chord.alt !== event.altKey) return false;
  // "/" is a shifted key on many layouts (German: Shift+7): ignore Shift there.
  if (chord.key !== "/" && !!chord.shift !== event.shiftKey) return false;
  // The workspace chord stands for all of 1..9.
  if (chord.key === "1") return /^[1-9]$/.test(key);
  return chord.key === key;
}

export interface Hit {
  action: Action;
  /** Workspace number 1-9 for "workspace". */
  index?: number;
  binding: Binding;
}

export interface KeyContext {
  host: Host;
  mac: boolean;
  /** Focus is inside the terminal. */
  terminal: boolean;
  /** A dialog is open. */
  modal: boolean;
  /** Focus is in a text field: on macOS Option types characters (ñ, ¡, ∑)
   * and moves the caret there, so Option-only chords stay with the field. */
  field?: boolean;
}

/** The app shortcut an event triggers, or null. Never during IME input. */
export function matchKey(event: KeyEventLike, ctx: KeyContext): Hit | null {
  if (event.isComposing || event.keyCode === 229) return null;
  if (event.getModifierState("AltGraph")) return null;
  if (!event.ctrlKey && !event.metaKey && !event.altKey) return null;
  const key = eventKey(event);
  for (const binding of KEYMAP) {
    if (ctx.terminal && !binding.inTerminal) continue;
    if (ctx.modal && !binding.inModal) continue;
    for (const chord of chordsFor(binding, ctx.host)) {
      if (ctx.mac && ctx.field && chord.alt && !chord.mod) continue;
      if (!matches(chord, event, key, ctx.mac)) continue;
      return binding.action === "workspace" ? { action: "workspace", index: Number(key), binding } : { action: binding.action, binding };
    }
  }
  return null;
}

/** A hit as if its keys were pressed: the palette runs commands this way. */
export function hitFor(action: Action, index?: number): Hit {
  const binding = KEYMAP.find((b) => b.action === action) ?? KEYMAP[0];
  return { action, binding, index };
}

/** Step through the sidebar's threads; wraps around. */
export function stepThread<T>(order: readonly T[], current: T | null, direction: 1 | -1): T | null {
  if (!order.length) return null;
  const at = current === null ? -1 : order.indexOf(current);
  if (at < 0) return direction > 0 ? order[0] : order[order.length - 1];
  return order[(at + direction + order.length) % order.length];
}

export function detectHost(): Host {
  if (typeof window === "undefined") return "browser";
  if ((window as { __PERCH_DESKTOP__?: unknown }).__PERCH_DESKTOP__) return "desktop";
  if (window.matchMedia?.("(display-mode: standalone)").matches) return "pwa";
  return "browser";
}

export function detectMac(): boolean {
  if (typeof navigator === "undefined") return false;
  return /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent);
}

/** Case-insensitive start offsets of `needle` in `text`. */
export function matchOffsets(text: string, needle: string): number[] {
  const hay = text.toLowerCase();
  const want = needle.toLowerCase();
  const out: number[] = [];
  if (!want) return out;
  for (let at = hay.indexOf(want); at >= 0; at = hay.indexOf(want, at + want.length)) out.push(at);
  return out;
}
