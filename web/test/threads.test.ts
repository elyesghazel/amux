import assert from "node:assert/strict";
import { test } from "node:test";
import type { AgentMeta, PaneMeta } from "../src/protocol.ts";
import { archivedThreads, threadChoices } from "../src/threads.ts";

const agent = (over: Partial<AgentMeta> = {}): AgentMeta => ({
  id: "a",
  provider: "claude",
  permission_mode: "default",
  last_event: 0,
  busy: false,
  running: true,
  pending: [],
  ...over,
});

const actions = (a: AgentMeta) => threadChoices(a).map((c) => `${c.action}${c.disabled ? "!" : ""}`);

test("an idle thread can be settled, archived and pinned", () => {
  assert.deepEqual(actions(agent()), ["settle", "archive", "pin"]);
  assert.deepEqual(actions(agent({ settled: true, pinned: true })), ["restore", "archive", "unpin"]);
});

test("a busy or parked thread cannot be put aside", () => {
  assert.deepEqual(actions(agent({ busy: true })), ["settle!", "archive!", "pin"]);
  assert.deepEqual(actions(agent({ brief: { state: "writing", since_ms: 0 } })), ["settle!", "archive!", "pin"]);
});

test("an archived thread only offers restore", () => {
  assert.deepEqual(actions(agent({ archived: true })), ["restore"]);
});

test("only archived threads are listed as archived", () => {
  const pane = (id: number, a?: AgentMeta) => ({ id, agent: a }) as PaneMeta;
  const list = archivedThreads([pane(1, agent({ archived: true })), pane(2, agent()), pane(3), pane(4, agent({ archived: true }))]);
  assert.deepEqual(list.map((p) => p.id), [4, 1]);
});
