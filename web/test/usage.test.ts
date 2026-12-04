// node --test test/  (Node 22.6+ strips the types)
import { test } from "node:test";
import assert from "node:assert/strict";
import { confirmText, ringShare, usageRows } from "../src/usage.ts";
import type { PaneMeta, ProviderUsage } from "../src/protocol.ts";

const NOW = 1_000_000;

const usage = (provider: string, over: Partial<ProviderUsage> = {}): ProviderUsage => ({
  provider,
  windows: [
    { kind: "five_hour", used: 42, resets_at: NOW + 3600 },
    { kind: "weekly", used: 61, resets_at: NOW + 86_400 },
  ],
  updated_at: NOW,
  ...over,
});

const parked = (id: number, provider: string, resume_at?: number): PaneMeta =>
  ({ id, agent: { provider, busy: false, limit: { provider, event: 1, reason: "x", resume_at } } }) as unknown as PaneMeta;

test("rows go Claude then Codex, with parked agents and the earliest resume", () => {
  const rows = usageRows([usage("codex", { resets: 2 }), usage("claude")], [parked(1, "codex", NOW + 90), parked(2, "codex", NOW + 60)], NOW);
  assert.deepEqual(rows.map((r) => r.provider), ["claude", "codex"]);
  assert.equal(rows[0].atLimit, false);
  assert.equal(ringShare(rows[0]), 42);
  assert.equal(rows[1].atLimit, true);
  assert.equal(ringShare(rows[1]), 100);
  assert.equal(rows[1].paused.length, 2);
  assert.equal(rows[1].resumesAt, NOW + 60);
  assert.equal(rows[1].resets, 2);
  assert.equal(rows[0].resets, 0);
});

test("a window past its reset is not shown, and a parked agent alone gets a row", () => {
  const old = usage("claude", { windows: [{ kind: "five_hour", used: 100, resets_at: NOW - 1 }] });
  const [row] = usageRows([old], [], NOW);
  assert.equal(row.fiveHour, null);
  assert.equal(row.atLimit, false);
  assert.equal(ringShare(row), null);
  assert.equal(usageRows([], [parked(1, "codex")], NOW)[0].atLimit, true);
});

test("the confirm says what is left and that it is final", () => {
  const [row] = usageRows([usage("codex", { resets: 2 })], [parked(1, "codex")], NOW);
  const text = confirmText(row, "Codex");
  assert.match(text.what, /1 agent paused at the limit resume/);
  assert.match(text.left, /1 of 2 free resets left.*can't be undone/);
});

