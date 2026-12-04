// node --test test/  (Node 22.6+ strips the types)
import { test } from "node:test";
import assert from "node:assert/strict";
import { planSummary } from "../src/plan.ts";
import type { AgentPlan } from "../src/protocol.ts";

const plan = (items: AgentPlan["items"]): AgentPlan => ({ items, provider: "claude", updated_ms: 0 });

test("the summary names the item in progress by its active form", () => {
  const s = planSummary(
    plan([
      { text: "Read", status: "completed" },
      { text: "Test", active: "Testing", status: "in_progress" },
      { text: "Ship", status: "pending" },
    ]),
  );
  assert.equal(s.done, 1);
  assert.equal(s.total, 3);
  assert.equal(s.line, "Testing");
});

test("without an item in progress the next one is named", () => {
  const s = planSummary(plan([{ text: "Read", status: "completed" }, { text: "Ship", status: "pending" }]));
  assert.equal(s.line, "Next: Ship");
  assert.equal(s.current?.text, "Ship");
});

test("a finished plan says so", () => {
  const s = planSummary(plan([{ text: "Read", status: "completed" }]));
  assert.equal(s.line, "All done");
  assert.equal(s.current, null);
});
