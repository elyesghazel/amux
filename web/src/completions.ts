// Slash commands and `@path` in the composer (#82): what is being typed at the
// caret, which commands fit, and the text after picking one. The daemon's
// lists come from the agent and its folder, so they are checked again here
// and only ever shown and inserted as text.

import { hasInvisible } from "./visible.ts";

export interface SlashCommand {
  name: string;
  description: string;
  hint: string;
}

/** Most entries the menu shows. */
export const MENU_SIZE = 8;

const COMMAND_NAME = /^[A-Za-z0-9][A-Za-z0-9:_.-]{0,63}$/;

/** The `/name` being typed: only as the first word of the message, since
 * that is where the agent reads a command. */
export function slashAt(text: string, caret: number): { start: number; query: string } | null {
  const match = /^\/([A-Za-z0-9:_.-]*)$/.exec(text.slice(0, caret));
  return match ? { start: 0, query: match[1]! } : null;
}

/** The `@path` being typed right before the caret, or null. */
export function pathAt(text: string, caret: number): { start: number; query: string } | null {
  const match = /(?:^|[\s(])@([^\s@]*)$/.exec(text.slice(0, caret));
  return match ? { start: caret - match[1]!.length - 1, query: match[1]! } : null;
}

/** The commands that fit `query`: name starts first, then name contains. */
export function commandSuggestions(commands: SlashCommand[], query: string): SlashCommand[] {
  const q = query.toLowerCase();
  // The exact name first, so Enter on a typed-out name never picks a longer one.
  const exact = commands.filter((c) => c.name.toLowerCase() === q);
  const starts = [...exact, ...commands.filter((c) => !exact.includes(c) && c.name.toLowerCase().startsWith(q))];
  const contains = commands.filter((c) => !starts.includes(c) && c.name.toLowerCase().includes(q));
  return [...starts, ...contains].slice(0, MENU_SIZE);
}

/** `text` with `start`..`caret` (and the rest of that word) replaced by
 * `insert`, and where the caret goes. A folder (`src/`) gets no space, so
 * the next keys go on looking inside it. */
export function replaceWord(text: string, start: number, caret: number, insert: string): { text: string; caret: number } {
  const rest = text.slice(caret).replace(/^\S*/, "");
  const head = text.slice(0, start) + insert + (insert.endsWith("/") ? "" : " ");
  return { text: head + rest.replace(/^ /, ""), caret: head.length };
}

const str = (v: unknown): string => (typeof v === "string" ? v : "");

/** The `agent_commands` reply, keeping well-formed entries only. */
export function commandsOf(value: unknown): SlashCommand[] {
  const list = (value as { commands?: unknown } | null)?.commands;
  if (!Array.isArray(list)) return [];
  return list.flatMap((c) => {
    const o = (c && typeof c === "object" ? c : {}) as Record<string, unknown>;
    const name = str(o.name);
    if (!COMMAND_NAME.test(name)) return [];
    return [{ name, description: str(o.description).slice(0, 200), hint: str(o.hint).slice(0, 80) }];
  });
}

/** The `agent_files` reply: plain relative paths only. */
export function filesOf(value: unknown): string[] {
  const list = (value as { files?: unknown } | null)?.files;
  if (!Array.isArray(list)) return [];
  return list
    .filter(
      (p): p is string =>
        typeof p === "string" &&
        p.length > 0 &&
        p.length <= 4096 &&
        !p.startsWith("/") &&
        !/\s|[\u0000-\u001f\u007f]/.test(p) &&
        !hasInvisible(p) &&
        !p.split("/").includes(".."),
    )
    .slice(0, 30);
}
