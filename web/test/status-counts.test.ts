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
