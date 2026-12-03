// node --test test/  (Node 22.6+ strips the types)
import { test } from "node:test";
import assert from "node:assert/strict";
import { inline, parse, safeHref } from "../src/markdown.ts";

const flat = (v: unknown) => JSON.stringify(v);

test("raw html stays text", () => {
  const out = flat(parse("<script>alert(1)</script>\n\n<img src=x onerror=alert(1)>"));
  assert.ok(out.includes('"<script>alert(1)</script>"'));
  assert.ok(out.includes("<img src=x onerror=alert(1)>"));
  assert.ok(!/"t":"(html|raw)"/.test(out));
});

test("only http(s) and mailto links become links", () => {
  for (const bad of ["javascript:alert(1)", "JAVASCRIPT:alert(1)", " javascript:alert(1)", "data:text/html,x", "vbscript:x", "file:///etc/passwd", "//evil.example"]) {
    assert.equal(safeHref(bad), null, bad);
    const nodes = inline(`[x](${bad})`);
    assert.ok(nodes.every((n) => n.t !== "link"), bad);
  }
  assert.deepEqual(inline("[docs](https://example.com/a)"), [
    { t: "link", href: "https://example.com/a", c: [{ t: "text", v: "docs" }] },
  ]);
  assert.equal(safeHref("mailto:a@example.com"), "mailto:a@example.com");
  assert.equal(safeHref('https://example.com/"onmouseover=x'), null);
});

test("blocks: headings, lists, code, quotes, tables", () => {
  const b = parse("# Title\n\n- one\n- **two**\n\n1. a\n2. b\n\n```rust\nfn main() {}\n```\n\n> said\n\n| a | b |\n|---|---|\n| 1 | 2 |");
  assert.deepEqual(b.map((x) => x.t), ["h", "list", "list", "code", "quote", "table"]);
  assert.deepEqual(b[3], { t: "code", lang: "rust", v: "fn main() {}" });
  const list = b[2] as Extract<(typeof b)[number], { t: "list" }>;
  assert.equal(list.ordered, true);
  assert.equal(list.items.length, 2);
});

test("inline spans", () => {
  assert.deepEqual(inline("a `<b>` **c** _d_ snake_case_name"), [
    { t: "text", v: "a " },
    { t: "code", v: "<b>" },
    { t: "text", v: " " },
    { t: "strong", c: [{ t: "text", v: "c" }] },
    { t: "text", v: " " },
    { t: "em", c: [{ t: "text", v: "d" }] },
    { t: "text", v: " snake_case_name" },
  ]);
});

test("deep nesting is bounded", () => {
  assert.doesNotThrow(() => parse(">".repeat(5000) + " x"));
  assert.doesNotThrow(() => parse("- ".repeat(3000) + "x"));
  assert.doesNotThrow(() => inline("*".repeat(20000)));
  assert.doesNotThrow(() => inline("[".repeat(20000)));
  const t0 = Date.now();
  inline("*".repeat(200000) + "`".repeat(1000) + "[a](".repeat(20000) + "_x".repeat(50000));
  assert.ok(Date.now() - t0 < 2000, "inline parsing stays near linear");
});

test("block regexes stay linear on hostile lines", () => {
  const t0 = Date.now();
  parse("# a" + " ".repeat(20000) + "x");
  parse("a|b\n--" + " ".repeat(40000) + "x");
  parse("a|b\n" + " ".repeat(40000) + "|--" + " ".repeat(40000) + "x");
  parse("- ".repeat(20000) + "x\n" + "-".repeat(40000) + " x");
  assert.ok(Date.now() - t0 < 1000, "block parsing stays near linear");
});

test("headings drop closing hashes only", () => {
  assert.deepEqual(parse("## Title ##"), [{ t: "h", level: 2, c: [{ t: "text", v: "Title" }] }]);
  assert.deepEqual(parse("# C#"), [{ t: "h", level: 1, c: [{ t: "text", v: "C#" }] }]);
  assert.equal(parse("#nope")[0].t, "p");
  assert.deepEqual(parse("| a |\n| --- |\n| 1 |")[0].t, "table");
});
