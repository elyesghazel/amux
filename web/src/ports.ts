// Forwarded ports (#47): the `pane_ports` reply checked, and the preview
// URLs built from it. Everything in the reply is treated as untrusted.

import type { ForwardedPort } from "./protocol";

export interface PanePorts {
  /** `/port/<capability>/` on the daemon's own origin; null when the pane
   * has nothing to forward (its process ended). */
  base: string | null;
  /** Sorted by port, each port once. */
  ports: ForwardedPort[];
}

const BASE = /^\/port\/[A-Za-z0-9_-]+\/$/;
const NAME_MAX = 64;

export function validPort(port: unknown): port is number {
  return typeof port === "number" && Number.isInteger(port) && port > 0 && port < 65536;
}

/** The ports in a `pane_ports` reply, or null when it is a refusal or not
 * shaped like one. A base outside `/port/` is refused, so a reply can't
 * point the preview at another daemon route or another origin. */
export function parsePorts(reply: unknown): PanePorts | null {
  if (!reply || typeof reply !== "object") return null;
  const body = reply as { ok?: unknown; base?: unknown; ports?: unknown };
  if (body.ok !== true || !Array.isArray(body.ports)) return null;
  if (body.base === null) return { base: null, ports: [] };
  if (typeof body.base !== "string" || !BASE.test(body.base)) return null;
  const seen = new Map<number, ForwardedPort>();
  for (const item of body.ports) {
    if (!item || typeof item !== "object") continue;
    const { port, name } = item as { port?: unknown; name?: unknown };
    if (!validPort(port) || seen.has(port)) continue;
    seen.set(port, { port, name: typeof name === "string" ? name.slice(0, NAME_MAX) : "" });
  }
  return { base: body.base, ports: [...seen.values()].sort((a, b) => a.port - b.port) };
}

/** Whether two lists name the same ports with the same processes. */
export function samePorts(a: ForwardedPort[], b: ForwardedPort[]): boolean {
  return a.length === b.length && a.every((p, i) => p.port === b[i]!.port && p.name === b[i]!.name);
}

/** A path typed into the address field, starting with one `/`. */
export function normalPath(input: string): string {
  const path = input.trim().replace(/^[a-z]+:\/\/[^/]*/i, "").replace(/^localhost(:\d+)?/i, "");
  return "/" + path.replace(/^\/+/, "");
}

/** The preview URL of `port` at `path`, as a path on the daemon's origin, or
 * null when the path would leave the port's own prefix (`..`, `%2e%2e`,
 * backslashes): the page may only ever load from `${base}${port}/`. */
export function portUrl(base: string, port: number, path: string, origin: string): string | null {
  if (!BASE.test(base) || !validPort(port)) return null;
  const prefix = `${base}${port}/`;
  let url: URL;
  try {
    url = new URL(normalPath(path).slice(1), new URL(prefix, origin));
  } catch {
    return null;
  }
  if (url.origin !== new URL(origin).origin || !url.pathname.startsWith(prefix)) return null;
  return url.pathname + url.search + url.hash;
}

/** What the address field shows: the port as the page sees it. */
export function portAddress(port: number, path: string): string {
  return `localhost:${port}${normalPath(path)}`;
}
