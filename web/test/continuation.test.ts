// node --test test/  (Node 22.6+ strips the types)
import { test } from "node:test";
import assert from "node:assert/strict";
import { carriedMode, continueDraft, offersContinue, pastContinueAt } from "../src/continuation.ts";
import { visible } from "../src/visible.ts";
import type { AgentMeta, PaneMeta } from "../src/protocol.ts";

const agent = (over: Partial<AgentMeta> = {}): AgentMeta => ({
  id: "a1",
  provider: "claude",
  permission_mode: "default",
  last_event: 0,
  busy: false,
  running: true,
  pending: [],
  continue_at: 70,
  ...over,
});

const pane = (a: AgentMeta): PaneMeta => ({
  id: 7,
  title: "claude",
  name: null,
  cwd: "/srv/app",
  branch: "port-diagram",
  fg: "claude",
  ring: null,
  working: false,
  exited: null,
  last_message: null,
  parent: null,
  state: "idle",
  size: [80, 24],
  agent: a,
});

test("the offer shows from the threshold on and is hidden below it", () => {
  assert.equal(offersContinue(agent(), 69), false);
  assert.equal(offersContinue(agent(), 70), true);
  assert.equal(offersContinue(agent(), 100), true);
  assert.equal(offersContinue(agent(), null), false);
  assert.equal(offersContinue(agent({ continue_at: undefined }), 95), false);
  assert.equal(offersContinue(agent({ continue_at: 0 }), 95), false);
  assert.equal(pastContinueAt(agent({ continue_at: 50 }), 55), true);
});

test("no offer while a brief is asked for, at a limit or once settled", () => {
  assert.equal(offersContinue(agent({ brief: { state: "writing", since_ms: 1 } }), 80), false);
  assert.equal(offersContinue(agent({ brief: { state: "waiting", since_ms: 1 } }), 80), false);
  assert.equal(offersContinue(agent({ settled: true }), 80), false);
  assert.equal(offersContinue(agent({ limit: { provider: "claude", event: 1 } as AgentMeta["limit"] }), 80), false);
  // Still busy: offered all the same, the brief waits for the turn.
  assert.equal(offersContinue(agent({ busy: true }), 80), true);
});

test("Auto and Bypass are never carried over", () => {
  assert.deepEqual(carriedMode("claude", "bypassPermissions"), { mode: "default", was: "bypassPermissions" });
  assert.deepEqual(carriedMode("claude", "auto"), { mode: "default", was: "auto" });
  assert.deepEqual(carriedMode("codex", "default"), { mode: "untrusted", was: "default" });
  for (const mode of ["default", "acceptEdits", "plan"]) assert.deepEqual(carriedMode("claude", mode), { mode, was: null });
  for (const mode of ["untrusted", "read-only"]) assert.deepEqual(carriedMode("codex", mode), { mode, was: null });
});

test("the draft carries folder, model and a safe mode, and only once the brief is ready", () => {
  assert.equal(continueDraft(pane(agent())), null);
  assert.equal(continueDraft(pane(agent({ brief: { state: "writing", since_ms: 1 } }))), null);
  const ready = { state: "ready" as const, since_ms: 1, text: "Continue: x", event: 9 };
  const draft = continueDraft(pane(agent({ brief: ready, model: "claude-sonnet-5-5", permission_mode: "bypassPermissions" })));
  assert.deepEqual(draft, {
    from: 7,
    title: "claude",
    provider: "claude",
    model: "claude-sonnet-5-5",
    mode: "default",
    was: "bypassPermissions",
    cwd: "/srv/app",
    branch: "port-diagram",
    text: "Continue: x",
  });
  const codex = continueDraft(pane(agent({ provider: "codex", brief: ready, permission_mode: "read-only" })));
  assert.equal(codex?.provider, "codex");
  assert.equal(codex?.mode, "read-only");
});

test("a brief with markup stays text, and hidden characters show", () => {
  const html = "Continue: <img src=x onerror=alert(1)>\n<script>alert(2)</script> a‮b";
  const draft = continueDraft(pane(agent({ brief: { state: "ready", since_ms: 1, text: html, event: 3 } })));
  assert.equal(draft?.text, html);
  assert.equal(visible(draft!.text), "Continue: <img src=x onerror=alert(1)>\n<script>alert(2)</script> a<U+202E>b");
});

test("tag and soft hyphen characters are shown", () => {
  assert.equal(visible("a\u{e0041}\u00ADb"), "a<U+E0041><U+00AD>b");
});
