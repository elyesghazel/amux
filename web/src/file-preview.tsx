import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { baseName, download, fetchPreview, inFolder, previewFormat, type PreviewFormat } from "./files";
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

export function FilePreview({
  pane, folder, file, onSelect, onClose,
}: {
  pane: PaneId;
  folder: string | null;
  file: PreviewSelection | null;
  onSelect(file: PreviewSelection): void;
  onClose(): void;
}) {
  const [content, setContent] = useState<PreviewContent | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [downloadError, setDownloadError] = useState<string | null>(null);
  const [input, setInput] = useState("");
  const name = file ? visible(baseName(file.path)) : "Preview file";
  const closeButton = useRef<HTMLButtonElement>(null);
  const pathInput = useRef<HTMLInputElement>(null);
  useLayoutEffect(() => (pathInput.current ?? closeButton.current)?.focus({ preventScroll: true }), []);

  useEffect(() => {
    if (!file) return;
    const { path, format } = file;
    const request = new AbortController();
    let url: string | undefined;
    async function open() {
      try {
        const file = await fetchPreview(pane, path, format, request.signal);
        if (request.signal.aborted) return;
        if (format.kind === "html") {
          const { staticHtml } = await import("./html-preview");
          const text = await file.text();
          const markup = await staticHtml(text, request.signal);
          if (!request.signal.aborted) setContent({ kind: "html", markup });
        } else if (format.kind === "pdf") {
          const { default: View } = await import("./pdf-preview");
          if (!request.signal.aborted) setContent({ kind: "pdf", file, View });
        } else if (format.mime === "image/svg+xml") {
          // SVG is displayed only as an image. If opened via the browser's
          // context menu it stays a data document with an opaque origin.
          const src = await dataUrl(file);
          if (!request.signal.aborted) setContent({ kind: "image", src });
        } else {
          url = URL.createObjectURL(file);
          setContent({ kind: format.kind, src: url });
        }
      } catch (reason) {
        if (!request.signal.aborted) {
          setError(reason instanceof TypeError ? "Preview could not connect." : reason instanceof Error ? reason.message : "Preview could not be opened.");
        }
      }
    }
    void open();
    return () => {
      request.abort();
      if (url) URL.revokeObjectURL(url);
    };
  }, [pane, file]);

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
          {file && <span className="muted">{titles[file.format.kind]}</span>}
        </div>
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
