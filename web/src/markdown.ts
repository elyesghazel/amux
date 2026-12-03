// A small markdown parser for agent replies (screen 08). It returns a tree of
// plain data that markdown.tsx turns into React elements: there is no HTML
// path at all, so raw HTML in agent output stays literal text, and links keep
// only http(s) and mailto targets. Agent text is untrusted.

export type Inline =
  | { t: "text"; v: string }
  | { t: "code"; v: string }
  | { t: "strong"; c: Inline[] }
  | { t: "em"; c: Inline[] }
  | { t: "del"; c: Inline[] }
  | { t: "link"; href: string; c: Inline[] };

export type Block =
  | { t: "p"; c: Inline[] }
  | { t: "h"; level: number; c: Inline[] }
  | { t: "code"; lang: string; v: string }
  | { t: "quote"; c: Block[] }
  | { t: "list"; ordered: boolean; start: number; items: Block[][] }
  | { t: "table"; head: Inline[][]; rows: Inline[][][] }
  | { t: "hr" };

/** Only these link targets become links; anything else renders as text. */
export function safeHref(href: string): string | null {
  const h = href.trim();
  if (/^(https?:\/\/|mailto:)/i.test(h) && !/[\s<>"'`]/.test(h)) return h;
  return null;
}

const fence = /^ {0,3}(`{3,}|~{3,})\s*([\w+#.-]*)/;
// Every block regex stays linear: agent text can hold long lines built to
// make overlapping quantifiers backtrack.
const heading = /^ {0,3}(#{1,6})(?:[ \t]+(.*))?$/;
const bullet = /^( {0,3})([-*+])\s+(.*)$/;
const ordered = /^( {0,3})(\d{1,9})[.)]\s+(.*)$/;
const rule = /^ {0,3}([-*_])(\s*\1){2,}\s*$/;
const quote = /^ {0,3}>\s?(.*)$/;
// Tested against a trimmed line, so no leading or trailing whitespace runs.
const tableSep = /^\|?\s*:?-{2,}:?(?:\s*\|\s*:?-{2,}:?)*\s*\|?$/;

function cells(line: string): string[] {
  let s = line.trim();
  if (s.startsWith("|")) s = s.slice(1);
  if (s.endsWith("|") && !s.endsWith("\\|")) s = s.slice(0, -1);
  return s.split(/(?<!\\)\|/).map((c) => c.trim().replace(/\\\|/g, "|"));
}

export function parse(src: string, depth = 0): Block[] {
  const lines = src.replace(/\r\n?/g, "\n").split("\n");
  const out: Block[] = [];
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim()) {
      i++;
      continue;
    }
    const f = fence.exec(line);
    if (f) {
      const close = f[1];
      const body: string[] = [];
      i++;
      while (i < lines.length && !lines[i].trimStart().startsWith(close)) body.push(lines[i++]);
      i++;
      out.push({ t: "code", lang: f[2] || "", v: body.join("\n") });
      continue;
    }
    const h = heading.exec(line);
    if (h) {
      // A closing run of #s is decoration; (^|\s) keeps this replace linear.
      const text = (h[2] ?? "").trimEnd().replace(/(^|\s)#+$/, "").trimEnd();
      out.push({ t: "h", level: h[1].length, c: inline(text) });
      i++;
      continue;
    }
    if (rule.test(line)) {
      out.push({ t: "hr" });
      i++;
      continue;
    }
    if (quote.test(line) && depth < 8) {
      const body: string[] = [];
      while (i < lines.length && quote.test(lines[i])) body.push(quote.exec(lines[i++])![1]);
      out.push({ t: "quote", c: parse(body.join("\n"), depth + 1) });
      continue;
    }
    const b = bullet.exec(line) ?? ordered.exec(line);
    if (b && depth < 8) {
      const isOrdered = !bullet.test(line);
      const marker = isOrdered ? ordered : bullet;
      const items: string[][] = [];
      while (i < lines.length) {
        const m = marker.exec(lines[i]);
        if (m) {
          items.push([m[3]]);
          i++;
          continue;
        }
        // Indented continuation lines and nested lists belong to the item.
        if (lines[i].trim() && /^\s{2,}/.test(lines[i]) && items.length) {
          items[items.length - 1].push(lines[i].replace(/^\s{2,4}/, ""));
          i++;
          continue;
        }
        break;
      }
      out.push({
        t: "list",
        ordered: isOrdered,
        start: isOrdered ? Number(b[2]) : 1,
        items: items.map((it) => parse(it.join("\n"), depth + 1)),
      });
      continue;
    }
    if (line.includes("|") && i + 1 < lines.length && tableSep.test(lines[i + 1].trim())) {
      const head = cells(line).map(inline);
      i += 2;
      const rows: Inline[][][] = [];
      while (i < lines.length && lines[i].includes("|") && lines[i].trim()) rows.push(cells(lines[i++]).map(inline));
      out.push({ t: "table", head, rows });
      continue;
    }
    const para: string[] = [];
    while (
      i < lines.length &&
      lines[i].trim() &&
      !fence.test(lines[i]) &&
      !heading.test(lines[i]) &&
      !quote.test(lines[i]) &&
      !(para.length && (bullet.test(lines[i]) || ordered.test(lines[i])))
    ) {
      para.push(lines[i++]);
    }
    if (!para.length) para.push(lines[i++]);
    out.push({ t: "p", c: inline(para.join("\n")) });
  }
  return out;
}

const linkAt = /\[([^\]\n]{0,500})\]\(([^()\s]{0,2000}(?:\([^()\s]{0,500}\))?[^()\s]{0,500})\)/y;
const urlAt = /https?:\/\/[^\s<>"'`]{0,2000}[^\s<>"'`.,;:!?)\]]/iy;

/** Inline spans: `code`, **strong**, *em* / _em_, ~~del~~, [text](url) and bare urls. */
export function inline(src: string, depth = 0): Inline[] {
  const out: Inline[] = [];
  let text = "";
  const flush = () => {
    if (text) out.push({ t: "text", v: text });
    text = "";
  };
  // A mark with no closer after one position has none after any later one:
  // remembering that keeps "****…" linear instead of quadratic.
  const unclosed = new Set<string>();
  let i = 0;
  while (i < src.length) {
    const ch = src[i];
    if (ch === "\\" && i + 1 < src.length && /[\\`*_[\]()#+\-.!~|>]/.test(src[i + 1])) {
      text += src[i + 1];
      i += 2;
      continue;
    }
    if (ch === "`") {
      let n = 1;
      while (src[i + n] === "`") n++;
      const run = src.slice(i, i + n);
      const end = unclosed.has(run) ? -1 : src.indexOf(run, i + run.length);
      if (end < 0) unclosed.add(run);
      if (end > 0) {
        flush();
        out.push({ t: "code", v: src.slice(i + run.length, end).replace(/^ (.+) $/, "$1") });
        i = end + run.length;
        continue;
      }
    }
    if (depth < 6 && (ch === "*" || ch === "_" || ch === "~")) {
      let matched = false;
      for (const [mark, kind] of [
        ["**", "strong"],
        ["__", "strong"],
        ["~~", "del"],
        ["*", "em"],
        ["_", "em"],
      ] as const) {
        if (!src.startsWith(mark, i) || unclosed.has(mark)) continue;
        // Intraword underscores (snake_case) stay text.
        if (mark[0] === "_" && i > 0 && /\w/.test(src[i - 1])) continue;
        const end = src.indexOf(mark, i + mark.length + 1);
        if (end < 0) unclosed.add(mark);
        if (end < 0 || /\s/.test(src[i + mark.length])) continue;
        if (mark[0] === "_" && /\w/.test(src[end + mark.length] ?? "")) continue;
        flush();
        out.push({ t: kind, c: inline(src.slice(i + mark.length, end), depth + 1) });
        i = end + mark.length;
        matched = true;
        break;
      }
      if (matched) continue;
    }
    if (ch === "[" && depth < 6) {
      linkAt.lastIndex = i;
      const m = linkAt.exec(src);
      if (m) {
        flush();
        const href = safeHref(m[2]);
        if (href) out.push({ t: "link", href, c: inline(m[1], depth + 1) });
        else out.push({ t: "text", v: m[0] });
        i += m[0].length;
        continue;
      }
    }
    if ((ch === "h" || ch === "H") && (i === 0 || /[\s(]/.test(src[i - 1]))) {
      urlAt.lastIndex = i;
      const m = urlAt.exec(src);
      if (m) {
        flush();
        out.push({ t: "link", href: m[0], c: [{ t: "text", v: m[0] }] });
        i += m[0].length;
        continue;
      }
    }
    text += ch;
    i++;
  }
  flush();
  return out;
}
