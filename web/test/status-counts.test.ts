import { test } from "node:test";
import assert from "node:assert/strict";
import { statusCounters } from "../src/status-counts.ts";

test("every counter has a label and a tooltip", () => {
  const c = statusCounters(["working", "needs", "needs", "done", "idle"]);
  assert.deepEqual(
    c.map((x) => [x.kind, x.count, x.label]),
    [
      ["working", 1, "working"],
      ["needs", 2, "need you"],
      ["done", 1, "done"],
    ],
  );
  for (const x of c) {
    assert.ok(x.label.length > 0);
    assert.match(x.title, new RegExp(`^${x.count} `));
  }
  assert.equal(c[0].title, "1 agent is working");
  assert.equal(c[1].title, "2 agents need your input");
});

test("zero counters are all marked the same way", () => {
  const c = statusCounters([]);
  assert.ok(c.every((x) => x.zero && x.count === 0));
  assert.equal(c[2].title, "0 agents have finished");
  const d = statusCounters(["done"]);
  assert.deepEqual(d.map((x) => x.zero), [true, true, false]);
});

test("singular and plural wording", () => {
  const one = statusCounters(["working", "needs", "done"]);
  assert.deepEqual(one.map((x) => x.title), ["1 agent is working", "1 agent needs your input", "1 agent has finished"]);
  assert.equal(one[1].label, "needs you");
  const two = statusCounters(["working", "working", "needs", "needs", "done", "done"]);
  assert.deepEqual(two.map((x) => x.title), ["2 agents are working", "2 agents need your input", "2 agents have finished"]);
  assert.equal(two[1].label, "need you");
});

test("the stylesheet styles the counter classes the component emits", async () => {
  const { readFile } = await import("node:fs/promises");
  const css = await readFile(new URL("../src/styles.css", import.meta.url), "utf8");
  assert.ok(css.includes(".statusbar .st-needs:not(.zero)"));
  assert.ok(css.includes(".statusbar .st-count.zero"));
  for (const c of statusCounters([])) assert.ok(css.includes(`.sd.${c.kind}`), c.kind);
});
