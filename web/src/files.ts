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
