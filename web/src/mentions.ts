// @mentions in the composer (#36): which known profiles a message names, and
// the name being typed at the caret.

export interface Profile {
  handle: string;
  name: string;
  avatar?: string | null;
}

/** Most profiles one message names (the daemon's limit). */
export const MAX_ADDRESSED = 4;

/** The known profiles `text` addresses, in order, each once: a line that
 * starts with `@name`, as the daemon reads agents' replies. A name further
 * into a line ("don't ask @ada yet"), an address or an unknown name is text,
 * and the message goes to the thread's own agent. */
export function mentionedHandles(text: string, profiles: Profile[]): string[] {
  const known = new Set(profiles.map((p) => p.handle));
  const found = new Set<string>();
  for (const match of text.matchAll(/^[ \t]*@([a-z][a-z0-9-]*)(?=$|[\s,:])/gm)) {
    if (known.has(match[1]!)) found.add(match[1]!);
  }
  return [...found];
}

/** The `@name` being typed right before the caret, or null. */
export function mentionAt(text: string, caret: number): { start: number; query: string } | null {
  const match = /(?:^|[\s(])@([a-z0-9-]*)$/.exec(text.slice(0, caret));
  return match ? { start: caret - match[1]!.length - 1, query: match[1]! } : null;
}

/** The profiles that fit what was typed, handle matches first. */
export function suggestions(profiles: Profile[], query: string): Profile[] {
  const starts = profiles.filter((p) => p.handle.startsWith(query));
  const named = profiles.filter((p) => !starts.includes(p) && p.name.toLowerCase().startsWith(query));
  return [...starts, ...named].slice(0, 6);
}

/** `text` with the name at `start`..`caret` completed, and where the caret goes. */
export function complete(text: string, start: number, caret: number, handle: string): { text: string; caret: number } {
  const rest = text.slice(caret).replace(/^[a-z0-9-]*/, "");
  const head = `${text.slice(0, start)}@${handle} `;
  return { text: head + rest.replace(/^ /, ""), caret: head.length };
}

/** The `profiles` reply, keeping only well-formed entries. */
export function profilesOf(value: unknown): Profile[] {
  const list = (value as { profiles?: unknown } | null)?.profiles;
  return Array.isArray(list) ? list.flatMap((p) => profileOf(p) ?? []) : [];
}

export function profileOf(value: unknown): Profile | null {
  const p = value as Partial<Record<keyof Profile, unknown>> | null;
  if (typeof p?.handle !== "string" || typeof p.name !== "string") return null;
  return { handle: p.handle, name: p.name, avatar: typeof p.avatar === "string" ? p.avatar : null };
}
