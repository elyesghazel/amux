// node --test test/  (Node 22.6+ strips the types)
import { test } from "node:test";
import assert from "node:assert/strict";
import { composerQueues, sendNowLabel, stepTo, steers } from "../src/queue.ts";

const q = [
  { id: 4, text: "a" },
  { id: 7, text: "b" },
  { id: 9, text: "c" },
];

test("the composer queues while a turn runs or prompts wait", () => {
  assert.equal(composerQueues({ busy: true }), true);
  assert.equal(composerQueues({ busy: false, queue: q }), true);
  assert.equal(composerQueues({ busy: false, queue: [] }), false);
  assert.equal(composerQueues({ busy: false }), false);
});

test("moving stops at both ends", () => {
  assert.equal(stepTo(q, 4, -1), null);
  assert.equal(stepTo(q, 4, 1), 1);
  assert.equal(stepTo(q, 9, 1), null);
  assert.equal(stepTo(q, 9, -1), 1);
  assert.equal(stepTo(q, 99, 1), null);
});

test("send now steers only a running turn of a provider that can", () => {
  assert.equal(sendNowLabel({ busy: false, provider: "claude" }).label, "Send now");
  assert.equal(sendNowLabel({ busy: true, provider: "codex" }).title, "Add it to the running turn now");
  assert.match(sendNowLabel({ busy: true, provider: "acp" }).title, /takes no message/);
  assert.equal(steers("claude"), true);
  assert.equal(steers("other"), false);
});
