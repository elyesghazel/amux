import { test } from "node:test";
import assert from "node:assert/strict";
import { settingsKey } from "../src/shortcuts.ts";

type Key = Parameters<typeof settingsKey>[0];

function key(overrides: Partial<Key> = {}): Key {
  return {
    key: ",",
    ctrlKey: true,
    metaKey: false,
    altKey: false,
    shiftKey: false,
    isComposing: false,
    getModifierState: () => false,
    ...overrides,
  };
}

test("Ctrl+comma and Cmd+comma open Settings", () => {
  assert.equal(settingsKey(key()), true);
  assert.equal(settingsKey(key({ ctrlKey: false, metaKey: true })), true);
});

test("Settings leaves plain commas, other chords and IME input alone", () => {
  assert.equal(settingsKey(key({ ctrlKey: false })), false);
  assert.equal(settingsKey(key({ key: "." })), false);
  assert.equal(settingsKey(key({ metaKey: true })), false);
  assert.equal(settingsKey(key({ shiftKey: true })), false);
  assert.equal(settingsKey(key({ altKey: true })), false);
  assert.equal(settingsKey(key({ isComposing: true })), false);
  assert.equal(settingsKey(key({ getModifierState: (modifier) => modifier === "AltGraph" })), false);
});
