import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { baseName, download, fetchPreview, inFolder, previewFormat, previewTag, type PreviewFormat } from "./files";
import { Icon } from "./icons";
import type { PaneId } from "./protocol";
import { visible } from "./visible";

const titles = { html: "Static HTML", pdf: "PDF", image: "Image", video: "Video" };

type PreviewContent =
  | { kind: "html"; markup: DocumentFragment }
  | { kind: "pdf"; file: Blob; View: typeof import("./pdf-preview").default }
  | { kind: "image" | "video"; src: string };

export interface PreviewSelection {
  path: string;
  format: PreviewFormat;
}

function dataUrl(file: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result));
    reader.onerror = () => reject(reader.error);
    reader.readAsDataURL(file);
  });
}

function HtmlPreview({ markup }: { markup: DocumentFragment }) {
  const host = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const element = host.current!;
    const root = element.shadowRoot ?? element.attachShadow({ mode: "open" });
    root.replaceChildren(markup.cloneNode(true));
  }, [markup]);
  return <div className="preview-html" ref={host} />;
}

/** What the agent is doing, so the preview can follow its file (#37). */
export interface PreviewActivity {
  /** Changes whenever a tool finished or a turn ended. */
  step: number;
  busy: boolean;
}

/** How often a working agent's open file is checked for changes. */
const livePoll = 2_500;
/** A changed file is fetched once its tag stays the same this long. */
const settleTime = 700;

function updatedAt(time: number): string {
  return new Date(time).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" });
}

export function FilePreview({
  pane, folder, file, activity, onSelect, onClose,
}: {
  pane: PaneId;
  folder: string | null;
  file: PreviewSelection | null;
  activity?: PreviewActivity;
  onSelect(file: PreviewSelection): void;
  onClose(): void;
}) {
  const [content, setContent] = useState<PreviewContent | null>(null);
  const [error, setError] = useState<string | null>(null);
  // Live updates: the version shown, a fetch again on each new `revision`.
  const [revision, setRevision] = useState(0);
  const shownTag = useRef<string | null | undefined>(undefined);
  // A fetch is running: checks wait, so no automatic reload aborts it.
  const loading = useRef(false);
  const [refreshed, setRefreshed] = useState<number | null>(null);
  const [stale, setStale] = useState<string | null>(null);
  const [downloadError, setDownloadError] = useState<string | null>(null);
  const [input, setInput] = useState("");
  const name = file ? visible(baseName(file.path)) : "Preview file";
  const closeButton = useRef<HTMLButtonElement>(null);
  const pathInput = useRef<HTMLInputElement>(null);
  useLayoutEffect(() => (pathInput.current ?? closeButton.current)?.focus({ preventScroll: true }), []);

  // A replaced image or video releases its object URL once it is off screen.
  useEffect(() => {
    const src = content && (content.kind === "image" || content.kind === "video") ? content.src : null;
    return () => {
      if (src?.startsWith("blob:")) URL.revokeObjectURL(src);
    };
  }, [content]);

  useEffect(() => {
    if (!file) return;
    const { path, format } = file;
    const request = new AbortController();
    let url: string | undefined;
    let shown = false;
    const reload = revision > 0;
    async function open() {
      loading.current = true;
      try {
        const { blob: file, tag } = await fetchPreview(pane, path, format, request.signal);
        if (request.signal.aborted) return;
        const show = (next: PreviewContent) => {
          shown = true;
          shownTag.current = tag;
          setContent(next);
          setStale(null);
          if (reload) setRefreshed(Date.now());
        };
        if (format.kind === "html") {
          const { staticHtml } = await import("./html-preview");
          const text = await file.text();
          const markup = await staticHtml(text, request.signal);
          if (!request.signal.aborted) show({ kind: "html", markup });
        } else if (format.kind === "pdf") {
          const { default: View } = await import("./pdf-preview");
          if (!request.signal.aborted) show({ kind: "pdf", file, View });
        } else if (format.mime === "image/svg+xml") {
          // SVG is displayed only as an image. If opened via the browser's
          // context menu it stays a data document with an opaque origin.
          const src = await dataUrl(file);
          if (!request.signal.aborted) show({ kind: "image", src });
        } else {
          url = URL.createObjectURL(file);
          show({ kind: format.kind, src: url });
        }
      } catch (reason) {
        if (!request.signal.aborted) {
          const message = reason instanceof TypeError ? "Preview could not connect." : reason instanceof Error ? reason.message : "Preview could not be opened.";
          // A failed update keeps the last good version on screen.
          if (reload) setStale(`Not updated: ${message}`);
          else setError(message);
        }
      } finally {
        if (!request.signal.aborted) loading.current = false;
      }
    }
    void open();
    return () => {
      request.abort();
      loading.current = false;
      if (url && !shown) URL.revokeObjectURL(url);
    };
  }, [pane, file, revision]);

  // Follow the file while the agent works: after each finished tool, and
  // every few seconds while it is busy, ask for the version tag and fetch
  // the file again only when it changed and then held still for a moment
  // (a file being written is not fetched over and over). Video, the largest
  // kind, is only flagged: Reload fetches it.
  const step = activity?.step;
  const busy = activity?.busy === true;
  useEffect(() => {
    if (!file || step === undefined) return;
    const request = new AbortController();
    let checking = false;
    let candidate: string | null = null;
    let settle: ReturnType<typeof setTimeout> | undefined;
    async function check() {
      if (checking || loading.current || document.hidden || shownTag.current === undefined) return;
      checking = true;
      try {
        const tag = await previewTag(pane, file!.path, request.signal);
        if (request.signal.aborted || !tag || tag === shownTag.current) {
          candidate = null;
        } else if (tag !== candidate) {
          candidate = tag;
          clearTimeout(settle);
          settle = setTimeout(() => void check(), settleTime);
        } else if (file!.format.kind === "video") {
          setStale("The file changed. Reload to see it.");
        } else {
          candidate = null;
          setRevision((r) => r + 1);
        }
      } catch (reason) {
        if (!request.signal.aborted && reason instanceof Error && !(reason instanceof TypeError)) setStale(`Not updated: ${reason.message}`);
      } finally {
        checking = false;
      }
    }
    const soon = setTimeout(() => void check(), 300);
    const poll = busy ? setInterval(() => void check(), livePoll) : undefined;
    return () => {
      request.abort();
      clearTimeout(soon);
      clearTimeout(settle);
      clearInterval(poll);
    };
  }, [pane, file, step, busy]);

  async function save() {
    if (file) setDownloadError(await download(pane, file.path));
  }

  return (
    <section
      className="file-preview"
      aria-label={file ? `Preview ${name}` : name}
      onKeyDown={(event) => {
        if (event.key === "Escape" && !event.defaultPrevented) {
          event.preventDefault();
          onClose();
        }
      }}
    >
      <header className="preview-header">
        <Icon name="file" />
        <div className="preview-title">
          <strong title={file ? visible(file.path) : undefined}>{name}</strong>
          {file && (
            <span className="muted">
              {titles[file.format.kind]}
              {refreshed !== null && ` · updated ${updatedAt(refreshed)}`}
            </span>
          )}
        </div>
        {file && activity && busy && content && (
          <span className="preview-live" title="Updates when the agent changes this file">Live</span>
        )}
        {file && content && (
          <button type="button" className="icon-btn preview-button" aria-label={`Reload ${name}`} title="Reload"
            onClick={() => setRevision((r) => r + 1)}>
            <Icon name="refresh" />
          </button>
        )}
        {file && (
          <button type="button" className="icon-btn preview-button" aria-label={`Download ${name}`} onClick={() => void save()}>
            <Icon name="download" />
          </button>
        )}
        <button type="button" className="icon-btn preview-button" aria-label="Close preview" ref={closeButton} onClick={onClose}>
          <Icon name="x" />
        </button>
      </header>
      {downloadError && <p className="preview-status error" role="status">{downloadError}</p>}
      {stale && content && <p className="preview-status error" role="status">{visible(stale)}</p>}
      <div className="preview-body" tabIndex={0} aria-label="File contents">
        {!file ? (
          <form className="preview-path" onSubmit={(event) => {
            event.preventDefault();
            const path = inFolder(input, folder);
            const format = path && previewFormat(path);
            if (path && format) onSelect({ path, format });
            else setError("Enter the path to an HTML, PDF, image or video file in the agent's folder.");
          }}>
            <label className="dlg-l">
              File path in the agent's folder
              <span className="dlg-in"><input ref={pathInput} value={input} placeholder="output/report.pdf"
                onChange={(event) => { setInput(event.target.value); setError(null); }}
                autoComplete="off" autoCapitalize="off" spellCheck={false} required /></span>
            </label>
            {error && <p className="error" role="status">{error}</p>}
            <button type="submit" className="button primary">Open preview</button>
          </form>
        ) : error ? (
          <p className="preview-status error" role="status">{visible(error)}</p>
        ) : !content ? (
          <p className="preview-status muted" role="status">Opening preview…</p>
        ) : content.kind === "html" ? (
          <HtmlPreview markup={content.markup} />
        ) : content.kind === "pdf" ? (
          <content.View file={content.file} onError={setError} />
        ) : content.kind === "image" ? (
          <img className="preview-media" src={content.src} alt={name} onError={() => setError("This image could not be displayed.")} />
        ) : (
          <video className="preview-media" src={content.src} controls playsInline aria-label={name}
            onError={() => setError("This browser could not play the video. Download it to open it.")} />
        )}
      </div>
    </section>
  );
}
