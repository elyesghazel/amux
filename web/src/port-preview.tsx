// Forwarded ports as a preview beside a pane (#47). The page comes from the
// daemon under `/port/<capability>/<port>/`, served with a sandbox CSP, and
// the frame is sandboxed here too: never `allow-same-origin` or top
// navigation, so the page has an opaque origin and can't reach this app, its
// token or the daemon API. Nothing is read from or posted to the frame.

import { type RefObject, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Icon } from "./icons";
import type { ForwardedPort, PaneId } from "./protocol";
import { type PanePorts, normalPath, portAddress, portUrl, samePorts } from "./ports";
import { visible } from "./visible";

/** How often a shown pane's ports are listed. */
const POLL_MS = 3_000;
/** After a failed listing (an older daemon, a dropped connection). */
const RETRY_MS = 15_000;

/** Inside the desktop app (Tauri). */
function inDesktopShell(): boolean {
  return "__TAURI_INTERNALS__" in window;
}

const SANDBOX = "allow-scripts allow-forms allow-popups allow-modals allow-downloads";

/** Whether `box` is on screen: in a shown view, in a visible tab. */
function useShown(box: RefObject<HTMLElement | null>): boolean {
  const [onScreen, setOnScreen] = useState(false);
  const [pageShown, setPageShown] = useState(() => !document.hidden);
  useEffect(() => {
    const change = () => setPageShown(!document.hidden);
    document.addEventListener("visibilitychange", change);
    return () => document.removeEventListener("visibilitychange", change);
  }, []);
  useEffect(() => {
    const el = box.current;
    if (!el) return;
    const observer = new IntersectionObserver((entries) => {
      const last = entries[entries.length - 1];
      if (last) setOnScreen(last.isIntersecting);
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, [box]);
  return onScreen && pageShown;
}

/** The ports processes in `pane` listen on, listed every few seconds while
 * the pane is on screen. The last good list stays while it is hidden or a
 * listing fails; null until the first one arrives. */
export function usePanePorts(
  pane: PaneId,
  list: ((pane: PaneId) => Promise<PanePorts | null>) | undefined,
  live: boolean,
  box: RefObject<HTMLElement | null>,
): PanePorts | null {
  const [ports, setPorts] = useState<PanePorts | null>(null);
  const shown = useShown(box);
  useEffect(() => setPorts(null), [pane]);
  useEffect(() => {
    if (!list || !live || !shown) return;
    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    async function poll() {
      const next = await list!(pane).catch(() => null);
      if (stopped) return;
      if (next) {
        // A reply without a base (the process ended) keeps the last one, so
        // an open preview can say its port closed.
        setPorts((old) => {
          const base = next.base ?? old?.base ?? null;
          return old && old.base === base && samePorts(old.ports, next.ports) ? old : { base, ports: next.ports };
        });
      }
      timer = setTimeout(() => void poll(), next ? POLL_MS : RETRY_MS);
    }
    void poll();
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [pane, list, live, shown]);
  return ports;
}

function portLabel(p: ForwardedPort): string {
  return p.name ? `:${p.port} ${visible(p.name)}` : `:${p.port}`;
}

/** The "Preview :PORT" tab in a pane's header: opens the preview, or closes
 * it when it is open. Absent while nothing listens and no preview is open. */
export function PortTab({ ports, open, onToggle }: { ports: ForwardedPort[]; open: number | null; onToggle(): void }) {
  if (open === null && ports.length === 0) return null;
  const port = open ?? ports[0]!.port;
  const more = open === null ? ports.length - 1 : 0;
  const listening = ports.some((p) => p.port === port);
  return (
    <button
      type="button"
      className="port-tab"
      aria-pressed={open !== null}
      title={open !== null ? "Close the preview" : `Preview ${ports.map(portLabel).join(", ")}`}
      onMouseDown={(event) => event.stopPropagation()}
      onClick={onToggle}
    >
      <span className={`port-dot${listening ? " on" : ""}`} aria-hidden="true" />
      Preview
      <span className="mono">:{port}</span>
      {more > 0 && <span className="faint">+{more}</span>}
    </button>
  );
}

export function PortPreview({
  base, ports, port, machine, onPort, onClose,
}: {
  base: string;
  ports: ForwardedPort[];
  port: number;
  /** The machine the daemon runs on, for the footer. */
  machine: string;
  onPort(port: number): void;
  onClose(): void;
}) {
  const [path, setPath] = useState("/");
  const [input, setInput] = useState("/");
  const [load, setLoad] = useState(0);
  const closeButton = useRef<HTMLButtonElement>(null);
  useLayoutEffect(() => closeButton.current?.focus({ preventScroll: true }), []);
  useEffect(() => {
    setPath("/");
    setInput("/");
  }, [port]);

  const listening = ports.some((p) => p.port === port);
  const url = portUrl(base, port, path, window.location.origin);
  // The picker keeps a closed port, so the tab stays until it is closed.
  const choices = listening ? ports : [...ports, { port, name: "" }].sort((a, b) => a.port - b.port);

  return (
    <section
      className="port-preview"
      aria-label={`Preview of port ${port}`}
      onKeyDown={(event) => {
        if (event.key === "Escape" && !event.defaultPrevented) {
          event.preventDefault();
          onClose();
        }
      }}
    >
      <header className="preview-header port-bar">
        <button type="button" className="icon-btn preview-button" aria-label="Reload" title="Reload"
          disabled={!listening} onClick={() => setLoad((n) => n + 1)}>
          <Icon name="refresh" />
        </button>
        <form
          className="port-address"
          onSubmit={(event) => {
            event.preventDefault();
            const next = normalPath(input);
            setInput(next);
            setPath(next);
            setLoad((n) => n + 1);
          }}
        >
          <span className="mono faint">localhost:{port}</span>
          <input
            className="mono"
            value={input}
            onChange={(event) => setInput(event.target.value)}
            aria-label={`Path on ${portAddress(port, "/")}`}
            autoComplete="off"
            autoCapitalize="off"
            spellCheck={false}
            enterKeyHint="go"
          />
        </form>
        <select className="port-pick" value={port} aria-label="Port" onChange={(event) => onPort(Number(event.target.value))}>
          {choices.map((p) => (
            <option key={p.port} value={p.port}>
              {portLabel(p)}
            </option>
          ))}
        </select>
        <button type="button" className="icon-btn preview-button" aria-label="Open in a new tab" title="Open in a new tab"
          disabled={!listening || !url} onClick={() => url && window.open(url, "_blank", "noopener,noreferrer")}>
          <Icon name="external" />
        </button>
        <button type="button" className="icon-btn preview-button" aria-label="Close preview" ref={closeButton} onClick={onClose}>
          <Icon name="x" />
        </button>
      </header>
      <div className="preview-body port-body">
        {inDesktopShell() && listening && url ? (
          // The desktop shell's commands rely on no frame ever loading in
          // its window, so the page opens in the system browser instead.
          <p className="preview-status muted" role="status">
            <button type="button" className="button" onClick={() => window.open(url, "_blank", "noopener,noreferrer")}>
              Open :{port} in the browser
            </button>
          </p>
        ) : !listening ? (
          <p className="preview-status muted" role="status">Port {port} closed</p>
        ) : !url ? (
          <p className="preview-status error" role="status">This path can't be opened in the preview.</p>
        ) : (
          <iframe
            key={`${port}-${load}`}
            className="port-frame"
            src={url}
            sandbox={SANDBOX}
            referrerPolicy="no-referrer"
            title={`Page on ${portAddress(port, path)}`}
          />
        )}
      </div>
      <footer className="port-foot faint">
        forwarded from {machine ? visible(machine) : "this machine"} :{port} through perch, only you
      </footer>
    </section>
  );
}
