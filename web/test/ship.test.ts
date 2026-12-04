import assert from "node:assert/strict";
import { test } from "node:test";
import { safeUrl, unpushed } from "../src/ship-parse.ts";

test("only https PR links are clickable", () => {
  assert.equal(safeUrl("https://github.com/o/r/pull/7"), "https://github.com/o/r/pull/7");
  assert.equal(safeUrl("javascript:alert(1)"), null);
  assert.equal(safeUrl("http://github.com/o/r/pull/7"), null);
  assert.equal(safeUrl("https://x/\" onmouseover=1"), null);
  assert.equal(safeUrl(undefined), null);
});

test("a branch without a remote branch or with commits ahead can be pushed", () => {
  assert.equal(unpushed(null, null), true);
  assert.equal(unpushed("abc", 2), true);
  assert.equal(unpushed("abc", 0), false);
});
