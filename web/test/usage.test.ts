// node --test test/  (Node 22.6+ strips the types)
import { test } from "node:test";
import assert from "node:assert/strict";
import { confirmText, providerShare, ringShare, rowName, usageRows } from "../src/usage.ts";
import { TRAY_DEFAULTS, loadTray, menuText, saveTray, trayAction, trayModel, type TrayInput } from "../src/tray.ts";
import type { PaneMeta, ProviderUsage } from "../src/protocol.ts";

const NOW = 1_000_000;

const ACCOUNT: Record<string, string> = { claude: "00000000000000aa", codex: "00000000000000bb" };

const usage = (provider: string, over: Partial<ProviderUsage> = {}): ProviderUsage => ({
  provider,
  account: ACCOUNT[provider],
  label: provider,
  agents: provider === "codex" ? [1, 2] : [],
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
  assert.match(text.what, /1 agent paused at the limit resumes\./);
  assert.match(text.left, /1 of 2 free resets left.*can't be undone/);
});

test("two accounts of a provider keep their own resets and parked agents", () => {
  const work = usage("codex", { account: "1111111111111111", label: "work", agents: [1], resets: 3 });
  const own = usage("codex", { account: "2222222222222222", label: "own", agents: [2], resets: 1 });
  const rows = usageRows([work, own], [parked(2, "codex")], NOW);
  assert.deepEqual(rows.map((r) => [r.suffix, r.resets, r.paused.length]), [["work", 3, 0], ["own", 1, 1]]);
  assert.equal(rowName(rows[1], "Codex"), "Codex (own)");
  assert.equal(providerShare(rows, "codex"), 100);
  assert.match(confirmText(rows[1], "Codex").account, /"own" preset, used by 1 agent\./);
});

const input = (over: Partial<TrayInput> = {}): TrayInput => ({
  env: "vps",
  needs: [{ pane: 3, name: "claude", what: "wants git push" }],
  working: 2,
  rows: usageRows([usage("claude"), usage("codex", { resets: 2 })], [parked(1, "codex", NOW + 60)], NOW).map((r) => ({ ...r, name: r.provider })),
  latency: 38,
  nextRun: { name: "nightly", at: "06:00" },
  time: (s) => `t${s - NOW}`,
  ...over,
});

const labels = (m: ReturnType<typeof trayModel>) => m.items.map((i) => (i.separator ? "-" : i.label));

test("the tray shows the needs-you list by default and nothing else", () => {
  const model = trayModel(TRAY_DEFAULTS, input());
  assert.deepEqual(labels(model), ["Needs you (1)", "claude  wants git push"]);
  assert.equal(model.items[1].id, "open:3");
  assert.equal(model.attention, true);
  assert.equal(model.count, 1);
});

test("each setting adds its part to the menu", () => {
  const all = { count: false, needs: false, working: true, usage: true, latency: true, schedule: true, actions: true };
  const model = trayModel(all, input());
  assert.deepEqual(labels(model), [
    "2 agents working",
    "vps  38 ms",
    "Next run: nightly 06:00",
    "-",
    "Usage",
    "claude  42%, resets t3600",
    "codex  at limit, resumes t60",
    "Use free reset (1 of 2)…",
    "-",
    "New task",
    "Open inbox (1)",
    "Pause all agents…",
  ]);
  assert.equal(model.count, null, "the count is off");
  assert.equal(model.attention, true, "the dot stays");
  assert.equal(model.items.find((i) => i.label?.startsWith("Use free"))?.id, "reset:00000000000000bb");
  assert.equal(trayModel(all, input({ working: 0 })).items.at(-1)?.id, undefined, "nothing to pause");
});

test("menu text from agents can't hide or reorder anything", () => {
  assert.equal(menuText("a\nb\u202ec\u0007"), "a b c");
  assert.equal([...menuText("x".repeat(500))].length, 72);
});

test("only known tray ids become actions", () => {
  assert.deepEqual(trayAction("open:12"), { kind: "open", pane: 12 });
  assert.deepEqual(trayAction("reset:00000000000000bb"), { kind: "reset", account: "00000000000000bb" });
  assert.deepEqual(trayAction("tray-settings"), { kind: "settings" });
  for (const bad of ["open:x", "reset:", "reset:a b", "reset:codex", "quit", "", 3, null]) assert.equal(trayAction(bad), null, String(bad));
});

test("tray settings persist, and junk falls back to the defaults", () => {
  const data = new Map<string, string>();
  const storage = { getItem: (k: string) => data.get(k) ?? null, setItem: (k: string, v: string) => void data.set(k, v) };
  assert.deepEqual(loadTray(storage), TRAY_DEFAULTS);
  saveTray({ ...TRAY_DEFAULTS, usage: true, needs: false }, storage);
  assert.deepEqual(loadTray(storage), { ...TRAY_DEFAULTS, usage: true, needs: false });
  data.set("perch.tray", '{"usage":"yes","extra":1}');
  assert.deepEqual(loadTray(storage), TRAY_DEFAULTS);
  data.set("perch.tray", "{");
  assert.deepEqual(loadTray(storage), TRAY_DEFAULTS);
});
