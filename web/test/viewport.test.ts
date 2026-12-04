import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { keyboardUp, MIN_FIELD_PX, PHONE_QUERY, viewportVars } from "../src/viewport.ts";

const css = readFileSync(new URL("../src/styles.css", import.meta.url), "utf8");
const html = readFileSync(new URL("../index.html", import.meta.url), "utf8");

test("the app follows the visual viewport above the keyboard", () => {
  // Keyboard closed.
  assert.deepEqual(viewportVars({ height: 844, offsetTop: 0, scale: 1 }), { "--vvh": "844px", "--vvt": "0px" });
  // Keyboard open, iOS panned the visual viewport down the page.
  assert.deepEqual(viewportVars({ height: 508.4, offsetTop: 120.2, scale: 1 }), { "--vvh": "508px", "--vvt": "120px" });
});

test("a pinch zoom neither shrinks nor moves the app", () => {
  assert.deepEqual(viewportVars({ height: 422, offsetTop: 300, scale: 2 }), { "--vvh": "844px", "--vvt": "0px" });
});

test("odd values from the browser stay sane", () => {
  assert.deepEqual(viewportVars({ height: -5, offsetTop: -40, scale: 1 }), { "--vvh": "0px", "--vvt": "0px" });
});

/** The body of every `@media` block whose query matches touch screens. */
function touchBlocks(): string[] {
  const out: string[] = [];
  const re = /@media[^{]*\(pointer: coarse\)[^{]*\{/g;
  for (let m = re.exec(css); m; m = re.exec(css)) {
    let depth = 1;
    let i = re.lastIndex;
    for (; i < css.length && depth; i++) depth += css[i] === "{" ? 1 : css[i] === "}" ? -1 : 0;
    out.push(css.slice(re.lastIndex, i - 1));
  }
  return out;
}

test("every field is at least 16px on touch screens and in the phone layout", () => {
  const rule = touchBlocks()
    .flatMap((b) => [...b.matchAll(/([^{}]+)\{([^}]*)\}/g)])
    .find((m) => /font-size/.test(m[2]));
  assert.ok(rule, "a touch-screen font-size rule exists");
  const selectors = rule[1].split(",").map((s) => s.trim());
  for (const field of ["input", "textarea", "select", '[contenteditable]:not([contenteditable="false"])']) {
    assert.ok(selectors.includes(field), `${field} is covered`);
  }
  const size = /font-size:\s*max\((\d+)px,[^)]*\)\s*!important/.exec(rule[2]);
  assert.ok(size, "the size wins over every field's own rule");
  assert.ok(Number(size[1]) >= MIN_FIELD_PX);
  const query = css.slice(0, css.indexOf(rule[0])).split("@media").at(-1) ?? "";
  assert.match(query, /max-width: 720px/, "the phone layout is covered too");
});

test("zoom stays allowed", () => {
  const meta = /<meta name="viewport" content="([^"]*)"/.exec(html);
  assert.ok(meta);
  assert.doesNotMatch(meta[1], /maximum-scale|user-scalable/);
});

test("no height is measured against the layout viewport", () => {
  const code = css.replace(/\/\*[\s\S]*?\*\//g, "");
  assert.doesNotMatch(code, /\d(vh|svh|lvh)\b/);
  assert.match(code, /--vh1: calc\(var\(--vvh, 100dvh\) \/ 100\)/);
});

test("styles.css and the app agree on what the phone layout is", () => {
  const queries = [...css.matchAll(/@media ([^{]*)\{/g)].map((m) => m[1].trim()).filter((q) => q.includes("720px"));
  // Rules for every touch screen add a bare `(pointer: coarse)`; they cover
  // the phone layout as well.
  const phone = queries.filter((q) => !q.split(",").some((part) => part.trim() === "(pointer: coarse)"));
  assert.ok(phone.length >= 4);
  for (const q of phone) assert.equal(q, PHONE_QUERY);
});

test("the keyboard counts as up only when it takes real room", () => {
  assert.equal(keyboardUp({ height: 508, offsetTop: 0, scale: 1 }, 844), true);
  // Hardware keyboard, or Android's back button closed it: full height.
  assert.equal(keyboardUp({ height: 844, offsetTop: 0, scale: 1 }, 844), false);
  // Safari's toolbar collapsing is not a keyboard.
  assert.equal(keyboardUp({ height: 780, offsetTop: 0, scale: 1 }, 844), false);
  // A pinch zoom alone is not a keyboard.
  assert.equal(keyboardUp({ height: 422, offsetTop: 200, scale: 2 }, 844), false);
  assert.equal(keyboardUp({ height: 300, offsetTop: 0, scale: 1 }, 0), false);
});
