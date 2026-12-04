// node --test test/  (Node 22.6+ strips the types)
import { test } from "node:test";
import assert from "node:assert/strict";
import { desktopEnvironments, environmentKey, environmentList, environmentNote } from "../src/environments.ts";

const raw = { name: "vps", default: true, current: true, switchable: true, state: "online", ms: 38, since: null, checking: false };

test("the shell's list is taken apart field by field", () => {
  assert.deepEqual(environmentList({ list: [raw] }), [raw]);
  const [odd] = environmentList({ list: [null, 3, { name: "" }, { name: "x", state: "pwned", ms: -1, since: "y", current: "yes" }] });
  assert.deepEqual(odd, { name: "x", default: false, current: false, switchable: false, state: "unknown", ms: null, since: null, checking: false });
  for (const bad of [null, undefined, {}, { list: "vps" }, "vps"]) assert.deepEqual(environmentList(bad), []);
});

test("an offline environment says since when", () => {
  const [env] = environmentList({ list: [raw] });
  const time = (s: number) => `t${s}`;
  assert.equal(environmentNote(env, time), "38 ms");
  assert.equal(environmentNote({ ...env, state: "offline", ms: null, since: 5 }, time), "offline since t5");
  assert.equal(environmentNote({ ...env, state: "unknown", ms: null }, time), "checking…");
  assert.equal(environmentNote({ ...env, state: "invalid" }, time), "can't open");
});

test("Ctrl+Alt+digit switches, AltGr characters stay typing", () => {
  const key = (key: string, over = {}) => environmentKey({ key, ctrlKey: true, altKey: true, shiftKey: false, metaKey: false, ...over });
  assert.equal(key("1"), 0);
  assert.equal(key("9"), 8);
  assert.equal(key("0"), null);
  assert.equal(key("@"), null);
  assert.equal(key("2", { getModifierState: (k: string) => k === "AltGraph" }), null);
  assert.equal(key("1", { altKey: false }), null);
  assert.equal(key("1", { ctrlKey: false }), null);
  assert.equal(key("1", { shiftKey: true }), null);
});

test("a browser has no environments", () => {
  assert.equal(desktopEnvironments(), null);
});
