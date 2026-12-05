// The keyboard shortcut overlay (Ctrl+/) and the find-in-thread bar (Ctrl+F)
// of the default keymap (#111).
import { useEffect, useRef, useState } from "react";
import { Dialog } from "./palette";
import { type Binding, type Host, fixedKeysFor, matchOffsets, shortcutLabel } from "./keymap";

export function KeysOverlay({ host, mac, bindings, onEdit, onClose }: {
  host: Host;
  mac: boolean;
  bindings: readonly Binding[];
  onEdit(): void;
  onClose(): void;
}) {
  const close = useRef<HTMLButtonElement>(null);
  useEffect(() => close.current?.focus(), []);
  const where = host === "desktop" ? "the desktop app" : host === "pwa" ? "the installed app" : "this browser tab";
  return (
    <Dialog label="Keyboard shortcuts" className="keys-overlay" onClose={onClose}>
      <div
        className="keys-body"
        onKeyDown={(event) => {
          if (event.key === "Escape") {
            event.stopPropagation();
            onClose();
          }
        }}
      >
        <div className="keys-head">
          <h2>Keyboard shortcuts</h2>
          <div className="shortcut-actions">
            <button type="button" className="button small-btn" onClick={onEdit}>Edit shortcuts</button>
            <button ref={close} type="button" className="button small-btn" onClick={onClose}>Close</button>
          </div>
        </div>
        <p className="muted small">Keys for {where}.</p>
        <table className="keys-table">
          <tbody>
            {bindings.map((b) => (
              <tr key={b.action} data-action={b.action}>
                <td>{b.label}</td>
                <td>
                  <kbd>{shortcutLabel(b.action, host, mac, bindings)}</kbd>
                </td>
              </tr>
            ))}
            {fixedKeysFor(host, mac).map((k) => (
              <tr key={k.label}>
                <td>{k.label}</td>
                <td>
                  <kbd>{k.keys}</kbd>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </Dialog>
  );
}

type Highlights = { set(name: string, value: unknown): void; delete(name: string): void };
type HighlightCtor = new (...ranges: Range[]) => unknown;

function highlights(): { registry: Highlights; Highlight: HighlightCtor } | null {
  const registry = (globalThis.CSS as { highlights?: Highlights } | undefined)?.highlights;
  const Highlight = (globalThis as { Highlight?: HighlightCtor }).Highlight;
  return registry && Highlight ? { registry, Highlight } : null;
}

/** Every match of `needle` in the text under `root`, as ranges. */
function findRanges(root: Element, needle: string): Range[] {
  const ranges: Range[] = [];
  const walk = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, {
    acceptNode: (node) =>
      node.parentElement?.closest(".findbar, .xterm, [hidden], script, style")
        ? NodeFilter.FILTER_REJECT
        : NodeFilter.FILTER_ACCEPT,
  });
  for (let node = walk.nextNode(); node; node = walk.nextNode()) {
    for (const at of matchOffsets(node.textContent ?? "", needle)) {
      const range = document.createRange();
      range.setStart(node, at);
      range.setEnd(node, at + needle.length);
      ranges.push(range);
    }
  }
  return ranges;
}

/** Finds text in the open view, highlighted with the CSS Custom Highlight API
 * where the engine has it; focus stays in the field so Enter steps on. */
export function FindBar({ root, onClose }: { root: () => Element | null; onClose(): void }) {
  const input = useRef<HTMLInputElement>(null);
  const [text, setText] = useState("");
  const [hits, setHits] = useState<{ count: number; at: number } | null>(null);
  const ranges = useRef<Range[]>([]);
  const at = useRef(-1);
  useEffect(() => {
    input.current?.focus();
    return () => {
      highlights()?.registry.delete("perch-find");
      highlights()?.registry.delete("perch-find-cur");
    };
  }, []);
  function show() {
    const h = highlights();
    const cur = ranges.current[at.current];
    if (h) {
      h.registry.set("perch-find", new h.Highlight(...ranges.current));
      if (cur) h.registry.set("perch-find-cur", new h.Highlight(cur));
      else h.registry.delete("perch-find-cur");
    }
    cur?.startContainer.parentElement?.scrollIntoView({ block: "center" });
    setHits({ count: ranges.current.length, at: at.current });
  }
  function find(backwards: boolean) {
    const el = root();
    if (!text || !el) return;
    const fresh = findRanges(el, text);
    const same = fresh.length === ranges.current.length;
    ranges.current = fresh;
    if (!fresh.length) at.current = -1;
    else if (!same || at.current < 0) at.current = backwards ? fresh.length - 1 : 0;
    else at.current = (at.current + (backwards ? -1 : 1) + fresh.length) % fresh.length;
    show();
  }
  return (
    <div className="findbar" role="search" aria-label="Find in the thread">
      <input
        ref={input}
        value={text}
        placeholder="Find in the thread"
        aria-label="Find in the thread"
        aria-invalid={hits?.count === 0}
        onChange={(e) => {
          setText(e.target.value);
          ranges.current = [];
          at.current = -1;
          setHits(null);
        }}
        onKeyDown={(event) => {
          if (event.key === "Enter") {
            event.preventDefault();
            find(event.shiftKey);
          } else if (event.key === "Escape") {
            event.preventDefault();
            event.stopPropagation();
            onClose();
          }
        }}
      />
      {hits && <span className="muted small" aria-live="polite">{hits.count ? `${hits.at + 1} of ${hits.count}` : "Not found"}</span>}
      <button type="button" className="button small-btn" onClick={() => find(true)} aria-label="Previous match">
        Prev
      </button>
      <button type="button" className="button small-btn" onClick={() => find(false)} aria-label="Next match">
        Next
      </button>
      <button type="button" className="button small-btn" onClick={onClose}>
        Close
      </button>
    </div>
  );
}
