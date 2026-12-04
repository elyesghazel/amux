import assert from "node:assert/strict";
import { test } from "node:test";
import { askMention, takeMention, withMention } from "../src/mention-ask.ts";
import { roomRows, watchRows, when } from "../src/side-rows.ts";

const now = new Date(2026, 11, 4, 9, 0).getTime();
const at = (h: number, day = 4) => new Date(2026, 11, day, h, 0).getTime();

const watcher = (id: number, patch: object = {}) =>
  ({ id, name: `w${id}`, enabled: true, items: [], ignored: 0, ...patch }) as never;
const schedule = (id: number, patch: object = {}) =>
  ({ id, name: `s${id}`, enabled: true, runs: [], ...patch }) as never;
const item = (status: string, created_ms = at(6)) => ({ id: 1, status, title: "t", prompt: "", created_ms });
const run = (status: string, ms: number) => ({ id: 1, schedule: 1, scheduled_ms: ms, started_ms: ms, ended_ms: ms, status });

const metas = (watchers: never[], schedules: never[]) => watchRows(watchers, schedules, now).map((r) => [r.dot, r.meta]);

test("times: today by the clock, this week with the day, else the date", () => {
  assert.equal(when(at(6), now), "06:00");
  assert.equal(when(at(12, 5), now), "Sat 12:00");
  assert.equal(when(at(12, 20), now), "20 Dec");
});

test("a watcher says what it waits for, runs, or last did", () => {
  assert.deepEqual(
    metas(
      [
        watcher(1, { items: [item("pending"), item("done")] }),
        watcher(2, { items: [item("review"), item("needs_you")] }),
        watcher(3, { items: [item("running")] }),
        watcher(4, { items: [item("done", at(5)), item("failed", at(6))] }),
        watcher(5, { enabled: false }),
        watcher(6, { error: "gh not signed in" }),
        watcher(7, { last_poll: at(8) }),
      ],
      [],
    ),
    [
      ["needs", "1 waits"],
      ["needs", "2 wait"],
      ["working", "1 running"],
      ["failed", "ran 06:00, failed"],
      ["idle", "off"],
      ["failed", "failing"],
      ["idle", "checked 08:00"],
    ],
  );
});

test("a schedule says its last run while it is fresh, else the next one", () => {
  assert.deepEqual(
    metas(
      [],
      [
        schedule(1, { next_run: at(12), runs: [run("done", at(6))] }),
        schedule(2, { next_run: at(12), runs: [run("done", at(6, 3))] }),
        schedule(3, { next_run: at(12), runs: [run("skipped", at(8)), run("failed", at(6))] }),
        schedule(4, { next_run: at(12) }),
        schedule(5, { enabled: false, runs: [run("done", at(6))] }),
        schedule(6, { runs: [run("running", at(8))] }),
      ],
    ),
    [
      ["done", "ran 06:00, ok"],
      ["idle", "next 12:00"],
      ["failed", "ran 06:00, failed"],
      ["idle", "next 12:00"],
      ["idle", "off"],
      ["working", "running"],
    ],
  );
});

test("watchers and schedules are one list, the ones waiting first", () => {
  const rows = watchRows([watcher(1)], [schedule(1), schedule(2, { runs: [run("needs_you", at(8))] })], now);
  assert.deepEqual(rows.map((r) => `${r.kind}${r.id}`), ["schedule2", "watcher1", "schedule1"]);
  assert.deepEqual(watchRows(null, null, now), []);
});

test("a room is a thread with profiles in it", () => {
  const pane = (id: number, parent: number | null, agent: object | null) => ({ id, parent, agent });
  const projects = [
    {
      workspaces: [
        {
          ws: { id: 7 },
          agents: [
            pane(1, null, {}),
            pane(2, 1, { profile: { handle: "ada" } }),
            pane(3, 1, {}),
            pane(4, null, {}),
            pane(5, 4, null),
          ].map((p) => ({ pane: p, depth: 0 })),
        },
      ],
    },
  ] as never;
  const rows = roomRows(projects, (p) => (p.id === 2 ? "needs" : "idle"), (a, b) => (a === "needs" ? a : b));
  assert.deepEqual(rows.map((r) => [r.pane.id, r.ws, r.members.map((m) => m.id), r.activity]), [[1, 7, [2], "needs"]]);
});

test("a new room starts a mention on its own line", () => {
  assert.equal(withMention(""), "@");
  assert.equal(withMention("look at this \n"), "look at this\n@");
});

test("a mention ask is taken once, by its pane, and only while fresh", () => {
  askMention(3, 1000);
  assert.equal(takeMention(4, 1000), false);
  assert.equal(takeMention(3, 2000), true);
  assert.equal(takeMention(3, 2000), false);
  askMention(3, 1000);
  assert.equal(takeMention(3, 7000), false);
});
