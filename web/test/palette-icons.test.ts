import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const src = (f: string) => readFileSync(new URL(`../src/${f}`, import.meta.url), "utf8");

// Palette commands and settings sections declare `id: "...", ... icon: "..."`.
function iconsById(text: string): Map<string, string> {
  const out = new Map<string, string>();
  for (const m of text.matchAll(/id: "([^"]+)",\s*(?:name: "[^"]*",\s*)?icon: "([^"]+)"/g)) out.set(m[1], m[2]);
  return out;
}

test("only the search command uses the search icon", () => {
  const all = [...iconsById(src("App.tsx")), ...iconsById(src("palette.tsx"))];
  assert.ok(all.length > 20, `parsed ${all.length} commands`);
  const users = all.filter(([, icon]) => icon === "search").map(([id]) => id);
  assert.deepEqual(users, ["search"]);
  // Catches entries the id/icon pattern above does not parse.
  const raw = (src("App.tsx") + src("palette.tsx")).match(/icon: "search"/g) ?? [];
  assert.equal(raw.length, 1);
});

test("memory, reset zoom and shortcuts have their own icons", () => {
  const app = iconsById(src("App.tsx"));
  const settings = iconsById(src("palette.tsx"));
  assert.equal(app.get("memory"), "book");
  assert.equal(app.get("zoom-reset"), "frame");
  assert.equal(settings.get("memory"), "book");
  assert.equal(settings.get("shortcuts"), "keyboard");
});
