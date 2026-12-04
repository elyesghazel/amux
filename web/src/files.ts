// Files in and out of an agent's folder, over the daemon's `/files/<pane>`
// requests on this page's own origin. The browser sends the HttpOnly pairing
// cookie with them; no script ever sees the token.

import type { PaneId } from "./protocol";

export type Uploaded = { Ok: { path: string; name: string } } | { Err: string };

export function fileUrl(pane: PaneId, path: string): string {
  return `/files/${pane}?path=${encodeURIComponent(path)}`;
}

export function baseName(path: string): string {
  return path.slice(path.lastIndexOf("/") + 1);
}

/** `path` relative to the agent's folder, or null when it can't be inside it.
 * The daemon checks again; this only decides which paths get a link. */
export function inFolder(path: string, folder: string | null | undefined): string | null {
  let rest = path;
  if (path.startsWith("/")) {
    if (!folder) return null;
    const base = folder.endsWith("/") ? folder : `${folder}/`;
    if (!path.startsWith(base)) return null;
    rest = path.slice(base.length);
  }
  const parts = rest.split("/").filter((p) => p !== "" && p !== ".");
  if (!parts.length || parts.includes("..")) return null;
  return parts.join("/");
}

// One upload at a time from this page: the daemon allows a device only a few
// transfers at once, and a phone's uplink gains nothing from more.
let queue: Promise<unknown> = Promise.resolve();

/** Store `file` in the agent's uploads folder. An existing file is never
 * replaced: the new one gets the next free name. */
export function uploadFile(pane: PaneId, file: File, signal: AbortSignal): Promise<Uploaded> {
  const next = queue.then(() => put(pane, file, signal));
  queue = next;
  return next;
}

async function put(pane: PaneId, file: File, signal: AbortSignal): Promise<Uploaded> {
  if (signal.aborted) return { Err: "cancelled" };
  const url = `/files/${pane}?name=${encodeURIComponent(file.name || "upload")}&exists=rename`;
  try {
    const response = await fetch(url, { method: "PUT", body: file, signal, cache: "no-store" });
    const answer = (await response.json().catch(() => null)) as
      | { ok?: boolean; path?: unknown; name?: unknown; error?: unknown }
      | null;
    if (response.ok && answer?.ok && typeof answer.path === "string") {
      return { Ok: { path: answer.path, name: String(answer.name) } };
    }
    return { Err: typeof answer?.error === "string" ? answer.error : refusal(response.status) };
  } catch {
    if (signal.aborted) return { Err: "cancelled" };
    return { Err: "upload failed: the connection closed (offline, or the file is far over the size limit)" };
  }
}

function refusal(status: number): string {
  switch (status) {
    case 401:
      return "this browser is not paired";
    case 403:
      return "perch refused: this device or this file is not allowed";
    case 404:
      return "no such file in the agent's folder";
    case 413:
      return "the file is over the size limit";
    case 503:
      return "too many transfers right now; try again";
    default:
      return `perch refused the request (${status})`;
  }
}

export type PreviewFormat = { kind: "html" | "pdf" | "image" | "video"; mime: string };

export function previewFormat(path: string): PreviewFormat | undefined {
  const name = baseName(path);
  const dot = name.lastIndexOf(".");
  if (dot === -1) return;
  switch (name.slice(dot + 1).toLowerCase()) {
    case "htm":
    case "html": return { kind: "html", mime: "text/html" };
    case "pdf": return { kind: "pdf", mime: "application/pdf" };
    case "apng": return { kind: "image", mime: "image/apng" };
    case "avif": return { kind: "image", mime: "image/avif" };
    case "gif": return { kind: "image", mime: "image/gif" };
    case "jpeg":
    case "jpg": return { kind: "image", mime: "image/jpeg" };
    case "png": return { kind: "image", mime: "image/png" };
    case "svg": return { kind: "image", mime: "image/svg+xml" };
    case "webp": return { kind: "image", mime: "image/webp" };
    case "mp4":
    case "m4v": return { kind: "video", mime: "video/mp4" };
    case "mov": return { kind: "video", mime: "video/quicktime" };
    case "ogv": return { kind: "video", mime: "video/ogg" };
    case "webm": return { kind: "video", mime: "video/webm" };
  }
}

/** Reuse the normal download checks and bound client memory even when a
 * reverse proxy omits the length. The MIME comes from our display allowlist. */
export async function fetchPreview(
  pane: PaneId, path: string, format: PreviewFormat, signal: AbortSignal,
): Promise<{ blob: Blob; tag: string | null }> {
  const maxMiB = format.kind === "html" || format.mime === "image/svg+xml" ? 1 : format.kind === "video" ? 64 : 32;
  const limit = maxMiB * 1024 * 1024;
  const response = await fetch(fileUrl(pane, path), {
    signal, cache: "no-store", mode: "same-origin", redirect: "error",
  });
  if (!response.ok || !response.body) {
    await response.body?.cancel();
    throw new Error(refusal(response.status));
  }
  const tooLarge = `This file is over the ${maxMiB} MiB preview limit. Download it to open it.`;
  const reader = response.body.getReader();
  const chunks: BlobPart[] = [];
  let bytes = 0;
  try {
    if (Number(response.headers.get("content-length")) > limit) throw new Error(tooLarge);
    for (;;) {
      const { done, value } = await reader.read();
      if (done) return { blob: new Blob(chunks, { type: format.mime }), tag: response.headers.get("etag") };
      bytes += value.byteLength;
      if (bytes > limit) throw new Error(tooLarge);
      chunks.push(value);
    }
  } finally {
    void reader.cancel().catch(() => undefined);
  }
}

/** The file's version tag (#37), asked with `HEAD`: a live preview fetches
 * the file again only when it differs. Throws what went wrong. */
export async function previewTag(pane: PaneId, path: string, signal: AbortSignal): Promise<string | null> {
  const response = await fetch(fileUrl(pane, path), {
    method: "HEAD", signal, cache: "no-store", mode: "same-origin", redirect: "error",
  });
  if (!response.ok) throw new Error(refusal(response.status));
  return response.headers.get("etag");
}

/** Download a file the agent touched. Asks first, so that a refusal shows as
 * a message and not as a broken download. Returns what went wrong, or null. */
export async function download(pane: PaneId, path: string): Promise<string | null> {
  const url = fileUrl(pane, path);
  try {
    const response = await fetch(url, { method: "HEAD", cache: "no-store" });
    if (!response.ok) return refusal(response.status);
  } catch {
    return "download failed: not connected";
  }
  const link = document.createElement("a");
  link.href = url;
  link.download = baseName(path);
  document.body.append(link);
  link.click();
  link.remove();
  return null;
}

export function carriesFiles(data: DataTransfer | null): boolean {
  return !!data && Array.from(data.types).includes("Files");
}

/** A file dropped beside a drop target must not replace the app with it. */
export function guardDrops() {
  const guard = (event: DragEvent) => {
    if (event.defaultPrevented || !carriesFiles(event.dataTransfer)) return;
    event.preventDefault();
    if (event.type === "dragover") event.dataTransfer!.dropEffect = "none";
  };
  window.addEventListener("dragover", guard);
  window.addEventListener("drop", guard);
}
