// MCP server form helpers (#84): split a command line the way a shell would
// for plain quoting, and turn the add form into an `mcp_set` change.

import type { McpChange } from "./protocol";

/** Split on whitespace, keeping "double" or 'single' quoted parts together. */
export function splitCommand(text: string): string[] {
  const out: string[] = [];
  let word = "";
  let quote: string | null = null;
  let has = false;
  for (const ch of text) {
    if (quote) {
      if (ch === quote) quote = null;
      else word += ch;
    } else if (ch === '"' || ch === "'") {
      quote = ch;
      has = true;
    } else if (/\s/.test(ch)) {
      if (has || word) out.push(word);
      word = "";
      has = false;
    } else {
      word += ch;
    }
  }
  if (has || word) out.push(word);
  return out;
}

/** The folders field: one absolute path per line or comma. */
export function splitFolders(text: string): string[] {
  return text
    .split(/[\n,]+/)
    .map((p) => p.trim())
    .filter(Boolean);
}

/** A URL target, else a command. */
export function isUrl(target: string): boolean {
  return /^https?:\/\//i.test(target.trim());
}

/** The change that adds a server from the form: a command or a URL. */
export function newServerChange(target: string, folders: string): McpChange {
  const projects = splitFolders(folders);
  const change: McpChange = isUrl(target)
    ? { url: target.trim() }
    : { command: splitCommand(target) };
  if (projects.length) change.projects = projects;
  return change;
}
