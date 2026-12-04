// The sidebar's "New room" (#99): ask a thread's composer to start a mention.
// The composer may not be mounted yet, so the ask waits for it.

import type { PaneId } from "./protocol";

/** An ask nothing took within this long is dropped, so no `@` turns up later. */
const EXPIRES = 5000;

let pending: { pane: PaneId; at: number } | null = null;
let asked = 0;
const listeners = new Set<() => void>();

export function askMention(pane: PaneId, now = Date.now()) {
  pending = { pane, at: now };
  asked++;
  listeners.forEach((l) => l());
}

/** True once for the pane that was asked. */
export function takeMention(pane: PaneId, now = Date.now()): boolean {
  if (pending?.pane !== pane) return false;
  const fresh = now - pending.at < EXPIRES;
  pending = null;
  return fresh;
}

export const mentionAsks = {
  subscribe(listener: () => void) {
    listeners.add(listener);
    return () => void listeners.delete(listener);
  },
  count: () => asked,
};

/** `text` with a new line starting a mention, as the daemon reads them. */
export function withMention(text: string): string {
  const head = text.replace(/\s+$/, "");
  return head ? `${head}\n@` : "@";
}
