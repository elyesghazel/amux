// Files going into an agent: what the composer has attached, and the download
// links under the tool cards for files coming out.

import { type MouseEvent, useEffect, useRef, useState } from "react";
import { visible } from "./agent";
import { baseName, download, fileUrl, previewFormat, uploadFile } from "./files";
import type { PreviewSelection } from "./file-preview";
import { Icon } from "./icons";
import type { PaneId } from "./protocol";

export interface Attachment {
  key: number;
  name: string;
  size: number;
  /** Where the daemon stored it, once the upload is through. */
  path?: string;
  error?: string;
}

let nextKey = 1;

export function useAttachments(pane: PaneId) {
  const [list, setList] = useState<Attachment[]>([]);
  const running = useRef(new Map<number, AbortController>());

  // Leaving the pane stops what is still on the way.
  useEffect(() => {
    const uploads = running.current;
    return () => uploads.forEach((u) => u.abort());
  }, []);

  function update(key: number, change: Partial<Attachment>) {
    setList((all) => all.map((a) => (a.key === key ? { ...a, ...change } : a)));
  }

  function add(files: Iterable<File>) {
    for (const file of files) {
      const key = nextKey++;
      const upload = new AbortController();
      running.current.set(key, upload);
      setList((all) => [...all, { key, name: file.name || "upload", size: file.size }]);
      void uploadFile(pane, file, upload.signal).then((result) => {
        running.current.delete(key);
        if ("Ok" in result) update(key, { path: result.Ok.path, name: result.Ok.name });
        else update(key, { error: result.Err });
      });
    }
  }

  function remove(keys: number[]) {
    for (const key of keys) {
      running.current.get(key)?.abort();
      running.current.delete(key);
    }
    setList((all) => all.filter((a) => !keys.includes(a.key)));
  }

  return { list, add, remove };
}

/** The prompt that goes to the agent: the text, then the attached paths. */
export function withAttachments(text: string, files: Attachment[]): string {
  const paths = files.flatMap((a) => (a.path ? [`- ${a.path}`] : []));
  if (!paths.length) return text;
  const note = ["Attached files:", ...paths].join("\n");
  return text.trim() ? `${text.trimEnd()}\n\n${note}` : note;
}

function sizeText(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}

export function AttachmentList({ list, onRemove }: { list: Attachment[]; onRemove(key: number): void }) {
  if (!list.length) return null;
  return (
    <ul className="attachments" aria-label="Attached files">
      {list.map((a) => (
        <li key={a.key} className={a.error ? "failed" : a.path ? "ready" : "sending"} title={visible(a.path ?? a.name)}>
          <Icon name="file" />
          <span className="attachment-name">{visible(a.name)}</span>
          <span className="attachment-state" role="status">
            {a.error ? visible(a.error) : a.path ? sizeText(a.size) : "uploading"}
          </span>
          <button type="button" className="icon-btn" aria-label={`Remove ${visible(a.name)}`} onClick={() => onRemove(a.key)}>
            <Icon name="x" />
          </button>
        </li>
      ))}
    </ul>
  );
}

/** Actions for files in the agent's folder (`paths` relative to it). */
export function FileLinks({ pane, paths, cards, onPreview }: {
  pane: PaneId;
  paths: string[];
  cards?: boolean;
  onPreview(file: PreviewSelection, trigger: HTMLButtonElement): void;
}) {
  const [error, setError] = useState<string | null>(null);

  async function get(event: MouseEvent, path: string) {
    // Modified clicks keep what the browser does with a link.
    if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    setError(null);
    setError(await download(pane, path));
  }

  return (
    <div className={cards || paths.some(previewFormat) ? "tool-files outputs" : "tool-files"}>
      {paths.map((path) => {
        const format = previewFormat(path);
        if (!cards && !format) {
          return (
            <a key={path} className="file-link" href={fileUrl(pane, path)} download={baseName(path)}
              title={`Download ${visible(path)}`} onClick={(e) => void get(e, path)}>
              <Icon name="download" />
              <span>{visible(path)}</span>
            </a>
          );
        }
        return (
          <div key={path} className="file-card">
            <Icon name="file" />
            <div className="file-card-text">
              <span className="file-card-name">{visible(baseName(path))}</span>
              <span className="file-card-dir">{visible(path)}</span>
            </div>
            {format && (
              <button type="button" className="button small-btn preview-trigger" aria-label={`Preview ${visible(path)}`}
                onClick={(event) => onPreview({ path, format }, event.currentTarget)}>
                <Icon name="eye" />
                <span>Preview</span>
              </button>
            )}
            <a className="button small-btn file-download" href={fileUrl(pane, path)} download={baseName(path)}
              aria-label={`Download ${visible(path)}`} onClick={(e) => void get(e, path)}>
              <Icon name="download" />
              <span>Download</span>
            </a>
          </div>
        );
      })}
      {error && (
        <span className="error" role="status">
          {error}
        </span>
      )}
    </div>
  );
}
